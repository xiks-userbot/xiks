use crate::error::{CoreError, Result};
use portable_pty::{Child, ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

const DEFAULT_COLS: u16 = 88;
const DEFAULT_ROWS: u16 = 28;
const MIN_COLS: u16 = 20;
const MAX_COLS: u16 = 240;
const MIN_ROWS: u16 = 5;
const MAX_ROWS: u16 = 100;
const VT100_SCROLLBACK_ROWS: usize = 2000;
const MAX_SESSIONS: usize = 32;
const LIVE_DEBOUNCE: Duration = Duration::from_millis(800);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TermSpawnOptions {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub cols: u16,
    #[serde(default)]
    pub rows: u16,
}

impl Default for TermSpawnOptions {
    fn default() -> Self {
        Self {
            command: None,
            shell: None,
            cwd: None,
            cols: DEFAULT_COLS,
            rows: DEFAULT_ROWS,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TermSnapshot {
    pub id: String,
    pub shell: String,
    pub cwd: String,
    pub command: Option<String>,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub cols: u16,
    pub rows: u16,
    pub screen: String,
    pub scrollback_lines: u32,
    pub pid: Option<u32>,
    pub seq: u64,
    pub elapsed_ms: u64,
}

struct TermSessionInner {
    id: String,
    owner_module_id: String,
    shell: String,
    cwd: String,
    command: Option<String>,
    cols: AtomicU64,
    rows: AtomicU64,
    pid: Option<u32>,
    created_at: Instant,
    finished_at: Mutex<Option<Instant>>,
    running: AtomicBool,
    exit_code: AtomicI32,
    has_exit_code: AtomicBool,
    seq: AtomicU64,
    notify: Notify,
    parser: Mutex<vt100::Parser>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    watcher_handle: Mutex<Option<JoinHandle<()>>>,
}

impl TermSessionInner {
    fn current_size(&self) -> (u16, u16) {
        (
            self.cols.load(Ordering::Relaxed) as u16,
            self.rows.load(Ordering::Relaxed) as u16,
        )
    }

    fn elapsed_ms(&self) -> u64 {
        let end = self
            .finished_at
            .lock()
            .expect("term finished_at lock")
            .unwrap_or_else(Instant::now);
        end.saturating_duration_since(self.created_at).as_millis() as u64
    }

    fn exit_code_opt(&self) -> Option<i32> {
        self.has_exit_code
            .load(Ordering::Acquire)
            .then(|| self.exit_code.load(Ordering::Relaxed))
    }

    fn render_screen_tail(&self, max_lines: Option<usize>) -> (String, u32) {
        let mut p = self.parser.lock().expect("vt100 parser lock");
        p.screen_mut().set_scrollback(usize::MAX);
        let scrollback_total = p.screen().scrollback();
        p.screen_mut().set_scrollback(0);

        let raw = p.screen().contents();
        let trimmed = trim_trailing_blank_lines(&raw);
        let text = match max_lines {
            Some(limit) if limit > 0 => {
                let lines: Vec<&str> = trimmed.lines().collect();
                if lines.len() > limit {
                    lines[lines.len() - limit..].join("\n")
                } else {
                    trimmed
                }
            }
            _ => trimmed,
        };
        (text, scrollback_total as u32)
    }

    fn render_full_scrollback(&self, max_bytes: Option<usize>) -> String {
        let mut p = self.parser.lock().expect("vt100 parser lock");
        let (rows, cols) = p.screen().size();
        let rows_usize = usize::from(rows.get());
        let cols_u16 = cols.get();

        let mut all_lines = Vec::new();
        if p.screen().alternate_screen() {
            all_lines.extend(p.screen().rows(0, cols_u16));
        } else {
            p.screen_mut().set_scrollback(usize::MAX);
            let total_sb = p.screen().scrollback();
            let mut offset = 0usize;
            while offset < total_sb {
                p.screen_mut().set_scrollback(total_sb - offset);
                let take_count = rows_usize.min(total_sb - offset);
                all_lines.extend(p.screen().rows(0, cols_u16).take(take_count));
                offset += take_count;
            }
            p.screen_mut().set_scrollback(0);
            all_lines.extend(p.screen().rows(0, cols_u16));
        }

        while all_lines
            .last()
            .is_some_and(|line| line.trim_end().is_empty())
        {
            all_lines.pop();
        }
        let joined: String = all_lines
            .into_iter()
            .map(|l| l.trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n");

        match max_bytes {
            Some(limit) if joined.len() > limit && limit > 0 => {
                let mut start = joined.len() - limit;
                while start < joined.len() && !joined.is_char_boundary(start) {
                    start += 1;
                }
                joined[start..].to_string()
            }
            _ => joined,
        }
    }

    fn snapshot(&self, max_lines: Option<usize>) -> TermSnapshot {
        let (cols, rows) = self.current_size();
        let (screen, scrollback_lines) = self.render_screen_tail(max_lines);
        TermSnapshot {
            id: self.id.clone(),
            shell: self.shell.clone(),
            cwd: self.cwd.clone(),
            command: self.command.clone(),
            running: self.running.load(Ordering::Acquire),
            exit_code: self.exit_code_opt(),
            cols,
            rows,
            screen,
            scrollback_lines,
            pid: self.pid,
            seq: self.seq.load(Ordering::Acquire),
            elapsed_ms: self.elapsed_ms(),
        }
    }

    fn abort_watcher(&self) {
        if let Some(handle) = self
            .watcher_handle
            .lock()
            .expect("term watcher lock")
            .take()
        {
            handle.abort();
        }
    }

    fn write_bytes(&self, data: &[u8]) -> Result<()> {
        let mut w = self.writer.lock().expect("term writer lock");
        w.write_all(data)
            .and_then(|_| w.flush())
            .map_err(|e| CoreError::Plugin {
                module_id: self.owner_module_id.clone(),
                message: format!("terminal write failed: {e}"),
            })
    }

    fn send_signal(&self, signal: &str) -> Result<()> {
        let norm = signal.trim().to_ascii_lowercase();
        match norm.as_str() {
            "sigint" | "int" | "ctrl_c" | "ctrl-c" => {
                // Send ETX (^C) through the PTY line discipline so interactive programs on both
                // Unix and Windows ConPTY receive an interrupt cleanly.
                let _ = self.write_bytes(b"\x03");
                #[cfg(unix)]
                if let Some(pid) = self.pid {
                    unsafe {
                        let _ = libc::kill(pid as i32, libc::SIGINT);
                    }
                }
                Ok(())
            }
            "eof" | "ctrl_d" | "ctrl-d" => self.write_bytes(b"\x04"),
            "sigtstp" | "tstp" | "ctrl_z" | "ctrl-z" => self.write_bytes(b"\x1a"),
            "esc" | "escape" => self.write_bytes(b"\x1b"),
            "enter" | "cr" => self.write_bytes(b"\r"),
            "tab" => self.write_bytes(b"\t"),
            "sigterm" | "term" => {
                #[cfg(unix)]
                if let Some(pid) = self.pid {
                    let rc = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                    if rc == 0 {
                        return Ok(());
                    }
                }
                self.kill_child()
            }
            "sigkill" | "kill" => self.kill_child(),
            other => Err(CoreError::Ui(format!(
                "неизвестный сигнал терминала '{other}' (доступны: sigint, ctrl_d, ctrl_z, esc, enter, tab, sigterm, sigkill)"
            ))),
        }
    }

    fn kill_child(&self) -> Result<()> {
        if !self.running.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut killer = self.killer.lock().expect("term killer lock");
        if let Err(err) = killer.kill() {
            // `portable-pty` 0.9.0 `WinChildKiller::kill()` returns `Err(last_os_error)` with
            // `code == 0` when Windows `TerminateProcess` succeeded (`res != 0`).
            if err.raw_os_error() != Some(0) && self.running.load(Ordering::Acquire) {
                return Err(CoreError::Plugin {
                    module_id: self.owner_module_id.clone(),
                    message: format!("failed to kill terminal process: {err}"),
                });
            }
        }
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let cols = cols.clamp(MIN_COLS, MAX_COLS);
        let rows = rows.clamp(MIN_ROWS, MAX_ROWS);
        let nz_cols = NonZeroU16::new(cols).expect("clamped >= MIN_COLS");
        let nz_rows = NonZeroU16::new(rows).expect("clamped >= MIN_ROWS");
        self.master
            .lock()
            .expect("term master lock")
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| CoreError::Plugin {
                module_id: self.owner_module_id.clone(),
                message: format!("pty resize failed: {e}"),
            })?;
        self.parser
            .lock()
            .expect("vt100 parser lock")
            .screen_mut()
            .set_size(nz_rows, nz_cols);
        self.cols.store(u64::from(cols), Ordering::Relaxed);
        self.rows.store(u64::from(rows), Ordering::Relaxed);
        self.seq.fetch_add(1, Ordering::Release);
        self.notify.notify_waiters();
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct TerminalManager {
    inner: Arc<TerminalManagerState>,
}

#[derive(Default)]
struct TerminalManagerState {
    next_id: AtomicU64,
    sessions: RwLock<HashMap<String, Arc<TermSessionInner>>>,
    order: Mutex<VecDeque<String>>,
}

impl TerminalManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn(&self, module_id: &str, opts: TermSpawnOptions) -> Result<TermSnapshot> {
        let cols = if opts.cols == 0 {
            DEFAULT_COLS
        } else {
            opts.cols.clamp(MIN_COLS, MAX_COLS)
        };
        let rows = if opts.rows == 0 {
            DEFAULT_ROWS
        } else {
            opts.rows.clamp(MIN_ROWS, MAX_ROWS)
        };
        let nz_cols = NonZeroU16::new(cols).expect("clamped >= MIN_COLS");
        let nz_rows = NonZeroU16::new(rows).expect("clamped >= MIN_ROWS");

        let cwd_path = resolve_cwd(opts.cwd.as_deref())?;
        let cwd_display = cwd_path.to_string_lossy().to_string();
        let command_trimmed = opts
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let (shell_name, cmd_builder) =
            build_shell_command(opts.shell.as_deref(), command_trimmed.as_deref(), &cwd_path);

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| CoreError::Plugin {
                module_id: module_id.to_string(),
                message: format!("не удалось открыть PTY: {e}"),
            })?;

        let mut child: Box<dyn Child + Send + Sync> = pair
            .slave
            .spawn_command(cmd_builder)
            .map_err(|e| CoreError::Plugin {
                module_id: module_id.to_string(),
                message: format!("не удалось запустить '{shell_name}' в PTY: {e}"),
            })?;
        let pid = child.process_id();
        let killer = child.clone_killer();
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| CoreError::Plugin {
                module_id: module_id.to_string(),
                message: format!("pty reader failed: {e}"),
            })?;
        let writer = Arc::new(Mutex::new(pair.master.take_writer().map_err(|e| {
            CoreError::Plugin {
                module_id: module_id.to_string(),
                message: format!("pty writer failed: {e}"),
            }
        })?));

        let seq_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let term_id = format!("t{seq_id}");

        let session = Arc::new(TermSessionInner {
            id: term_id.clone(),
            owner_module_id: module_id.to_string(),
            shell: shell_name,
            cwd: cwd_display,
            command: command_trimmed,
            cols: AtomicU64::new(u64::from(cols)),
            rows: AtomicU64::new(u64::from(rows)),
            pid,
            created_at: Instant::now(),
            finished_at: Mutex::new(None),
            running: AtomicBool::new(true),
            exit_code: AtomicI32::new(0),
            has_exit_code: AtomicBool::new(false),
            seq: AtomicU64::new(1),
            notify: Notify::new(),
            parser: Mutex::new(vt100::Parser::new(nz_rows, nz_cols, VT100_SCROLLBACK_ROWS)),
            master: Mutex::new(pair.master),
            writer: Arc::clone(&writer),
            killer: Mutex::new(killer),
            watcher_handle: Mutex::new(None),
        });

        self.insert_session(Arc::clone(&session));

        let reader_sess = Arc::clone(&session);
        std::thread::Builder::new()
            .name(format!("xiks-pty-read-{term_id}"))
            .spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let chunk = &buf[..n];
                    let dsr_reply = {
                        let mut p = reader_sess.parser.lock().expect("vt100 parser lock");
                        p.process(chunk);
                        if chunk.windows(4).any(|w| w == b"\x1b[6n") {
                            let (r, c) = p.screen().cursor_position();
                            Some(format!("\x1b[{};{}R", r + 1, c + 1))
                        } else {
                            None
                        }
                    };
                    if let Some(reply) = dsr_reply
                        && let Ok(mut w) = reader_sess.writer.lock()
                    {
                        let _ = w.write_all(reply.as_bytes());
                        let _ = w.flush();
                    }
                    reader_sess.seq.fetch_add(1, Ordering::Release);
                    reader_sess.notify.notify_waiters();
                }
            })
            .map_err(|e| CoreError::Plugin {
                module_id: module_id.to_string(),
                message: format!("failed to spawn PTY reader thread: {e}"),
            })?;

        let wait_sess = Arc::clone(&session);
        std::thread::Builder::new()
            .name(format!("xiks-pty-wait-{term_id}"))
            .spawn(move || {
                let code = match child.wait() {
                    Ok(status) => status.exit_code() as i32,
                    Err(_) => -1,
                };
                *wait_sess.finished_at.lock().expect("term finished_at lock") =
                    Some(Instant::now());
                wait_sess.exit_code.store(code, Ordering::Relaxed);
                wait_sess.has_exit_code.store(true, Ordering::Release);
                wait_sess.running.store(false, Ordering::Release);
                wait_sess.seq.fetch_add(1, Ordering::Release);
                wait_sess.notify.notify_waiters();
            })
            .map_err(|e| CoreError::Plugin {
                module_id: module_id.to_string(),
                message: format!("failed to spawn PTY waiter thread: {e}"),
            })?;

        Ok(session.snapshot(None))
    }

    fn insert_session(&self, session: Arc<TermSessionInner>) {
        let mut map = self.inner.sessions.write().expect("term sessions lock");
        let mut order = self.inner.order.lock().expect("term order lock");

        if map.len() >= MAX_SESSIONS {
            if let Some(idx) = order.iter().position(|id| {
                map.get(id)
                    .is_some_and(|s| !s.running.load(Ordering::Acquire))
            }) && let Some(evicted_id) = order.remove(idx)
                && let Some(old) = map.remove(&evicted_id)
            {
                old.abort_watcher();
            } else if let Some(evicted_id) = order.pop_front()
                && let Some(old) = map.remove(&evicted_id)
            {
                old.abort_watcher();
                let _ = old.kill_child();
            }
        }

        order.push_back(session.id.clone());
        map.insert(session.id.clone(), session);
    }

    fn get_owned(&self, module_id: &str, term_id: &str) -> Result<Arc<TermSessionInner>> {
        let map = self.inner.sessions.read().expect("term sessions lock");
        let sess = map
            .get(term_id)
            .ok_or_else(|| CoreError::Ui(format!("сессия терминала '{term_id}' не найдена")))?;
        if sess.owner_module_id != module_id {
            return Err(CoreError::AccessDenied {
                reason: format!("модуль '{module_id}' не владеет терминалом '{term_id}'"),
            });
        }
        Ok(Arc::clone(sess))
    }

    pub fn snapshot(
        &self,
        module_id: &str,
        term_id: &str,
        max_lines: Option<usize>,
    ) -> Result<TermSnapshot> {
        Ok(self.get_owned(module_id, term_id)?.snapshot(max_lines))
    }

    pub fn scrollback(
        &self,
        module_id: &str,
        term_id: &str,
        max_bytes: Option<usize>,
    ) -> Result<String> {
        Ok(self
            .get_owned(module_id, term_id)?
            .render_full_scrollback(max_bytes))
    }

    pub fn write(&self, module_id: &str, term_id: &str, data: &[u8]) -> Result<()> {
        let sess = self.get_owned(module_id, term_id)?;
        if !sess.running.load(Ordering::Acquire) {
            return Err(CoreError::Ui(format!(
                "процесс '{term_id}' уже завершён; используйте повторный запуск"
            )));
        }
        sess.write_bytes(data)
    }

    pub fn signal(&self, module_id: &str, term_id: &str, signal: &str) -> Result<()> {
        self.get_owned(module_id, term_id)?.send_signal(signal)
    }

    pub fn resize(&self, module_id: &str, term_id: &str, cols: u16, rows: u16) -> Result<()> {
        self.get_owned(module_id, term_id)?.resize(cols, rows)
    }

    pub async fn wait(
        &self,
        module_id: &str,
        term_id: &str,
        timeout_ms: u32,
    ) -> Result<TermSnapshot> {
        let sess = self.get_owned(module_id, term_id)?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        while sess.running.load(Ordering::Acquire) {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let _ = tokio::time::timeout_at(deadline, sess.notify.notified()).await;
        }
        // Let the reader thread drain trailing output emitted right before process exit.
        if !sess.running.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        Ok(sess.snapshot(None))
    }

    pub fn close(&self, module_id: &str, term_id: &str, kill_running: bool) -> Result<bool> {
        let sess = {
            let mut map = self.inner.sessions.write().expect("term sessions lock");
            let Some(existing) = map.get(term_id) else {
                return Ok(false);
            };
            if existing.owner_module_id != module_id {
                return Err(CoreError::AccessDenied {
                    reason: format!("модуль '{module_id}' не владеет терминалом '{term_id}'"),
                });
            }
            map.remove(term_id)
        };
        let Some(sess) = sess else {
            return Ok(false);
        };
        sess.abort_watcher();
        if kill_running {
            let _ = sess.kill_child();
        }
        self.inner
            .order
            .lock()
            .expect("term order lock")
            .retain(|id| id != term_id);
        Ok(true)
    }

    pub fn list(&self, module_id: &str) -> Vec<TermSnapshot> {
        let map = self.inner.sessions.read().expect("term sessions lock");
        let order = self.inner.order.lock().expect("term order lock");
        order
            .iter()
            .filter_map(|id| map.get(id))
            .filter(|s| s.owner_module_id == module_id)
            .map(|s| s.snapshot(Some(10)))
            .collect()
    }

    pub fn cleanup_module(&self, module_id: &str) {
        let removed: Vec<Arc<TermSessionInner>> = {
            let mut map = self.inner.sessions.write().expect("term sessions lock");
            let mut order = self.inner.order.lock().expect("term order lock");
            let ids: Vec<String> = map
                .iter()
                .filter(|(_, s)| s.owner_module_id == module_id)
                .map(|(id, _)| id.clone())
                .collect();
            order.retain(|id| !ids.contains(id));
            ids.into_iter().filter_map(|id| map.remove(&id)).collect()
        };
        for sess in removed {
            sess.abort_watcher();
            let _ = sess.kill_child();
        }
    }

    /// Spawn a lightweight debounced task that notifies the owning module via `on_tick("term:<id>")`
    /// whenever the bound PTY receives output or exits, automatically stopping if `ui_session_id` closes.
    pub fn bind_ui(
        &self,
        module_id: &str,
        term_id: &str,
        ui_session_id: String,
        host: crate::plugin::HostBridge,
    ) -> Result<()> {
        let sess = self.get_owned(module_id, term_id)?;
        let registry = host.registry()?;
        let Some((driver, clean_host)) = registry.module_handle(module_id) else {
            return Err(CoreError::UnknownModule(module_id.to_string()));
        };

        let sess_bg = Arc::clone(&sess);
        let ui = host.ui_engine().clone();
        let loop_name = format!("term:{term_id}");
        let mut last_seq = sess.seq.load(Ordering::Acquire);
        let mut last_running = sess.running.load(Ordering::Acquire);

        let handle = tokio::spawn(async move {
            loop {
                if ui.get_session(&ui_session_id).is_none() {
                    break;
                }

                let cur_seq = sess_bg.seq.load(Ordering::Acquire);
                let cur_running = sess_bg.running.load(Ordering::Acquire);
                if cur_seq != last_seq || cur_running != last_running {
                    last_seq = cur_seq;
                    last_running = cur_running;
                    if let Err(err) = driver.on_tick(&clean_host, &loop_name).await {
                        tracing::debug!(
                            term_id = %sess_bg.id,
                            error = %err,
                            "terminal UI live update stopped"
                        );
                        break;
                    }
                    if !cur_running {
                        break;
                    }
                    tokio::time::sleep(LIVE_DEBOUNCE).await;
                    continue;
                }

                if !cur_running {
                    break;
                }
                sess_bg.notify.notified().await;
            }
        });

        let mut slot = sess.watcher_handle.lock().expect("term watcher lock");
        if let Some(prev) = slot.replace(handle) {
            prev.abort();
        }
        Ok(())
    }
}

fn trim_trailing_blank_lines(text: &str) -> String {
    let mut lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn resolve_cwd(raw: Option<&str>) -> Result<PathBuf> {
    let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let Some(spec) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(base);
    };
    let candidate = PathBuf::from(spec);
    let resolved = if candidate.is_absolute() {
        candidate
    } else {
        base.join(candidate)
    };
    if !resolved.is_dir() {
        return Err(CoreError::Ui(format!(
            "рабочая директория не существует: '{}'",
            resolved.display()
        )));
    }
    Ok(std::fs::canonicalize(&resolved).unwrap_or(resolved))
}

fn command_exists(exe: &str) -> bool {
    if PathBuf::from(exe).is_file() {
        return true;
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let p = dir.join(exe);
        if p.is_file() {
            return true;
        }
        #[cfg(windows)]
        if !exe.to_ascii_lowercase().ends_with(".exe") {
            let with_exe = dir.join(format!("{exe}.exe"));
            if with_exe.is_file() {
                return true;
            }
        }
    }
    false
}

fn build_shell_command(
    shell_override: Option<&str>,
    command: Option<&str>,
    cwd: &Path,
) -> (String, CommandBuilder) {
    let custom = shell_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    #[cfg(windows)]
    let shell = custom.unwrap_or_else(|| {
        if command.is_some() {
            "cmd.exe".to_string()
        } else if command_exists("pwsh.exe") {
            "pwsh.exe".to_string()
        } else if command_exists("powershell.exe") {
            "powershell.exe".to_string()
        } else {
            "cmd.exe".to_string()
        }
    });

    #[cfg(not(windows))]
    let shell = custom.unwrap_or_else(|| {
        if let Ok(env_shell) = std::env::var("SHELL")
            && !env_shell.trim().is_empty()
        {
            return env_shell;
        }
        if command_exists("bash") {
            "bash".to_string()
        } else {
            "sh".to_string()
        }
    });

    let mut builder = CommandBuilder::new(&shell);
    builder.cwd(cwd);
    builder.env("TERM", "xterm-256color");
    builder.env("COLORTERM", "truecolor");

    let lower = shell.to_ascii_lowercase();
    if let Some(cmd) = command {
        if lower.ends_with("cmd.exe") || lower == "cmd" {
            builder.args(["/C", cmd]);
        } else if lower.contains("pwsh") || lower.contains("powershell") {
            builder.args(["-NoLogo", "-NoProfile", "-Command", cmd]);
        } else {
            builder.args(["-c", cmd]);
        }
    } else if lower.contains("pwsh") || lower.contains("powershell") {
        builder.arg("-NoLogo");
    } else if !lower.ends_with("cmd.exe") && lower != "cmd" {
        builder.arg("-i");
    }

    (shell, builder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn terminal_manager_executes_command_and_handles_stdin_and_scrollback() {
        let mgr = TerminalManager::new();
        let snap = mgr
            .spawn(
                "test.term",
                TermSpawnOptions {
                    command: Some("echo XIKS_PTY_OK".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let done = mgr.wait("test.term", &snap.id, 5_000).await.unwrap();
        assert!(!done.running);
        assert_eq!(done.exit_code, Some(0));
        let log = mgr.scrollback("test.term", &snap.id, None).unwrap();
        assert!(
            done.screen.contains("XIKS_PTY_OK") || log.contains("XIKS_PTY_OK"),
            "screen={:?}, log={:?}",
            done.screen,
            log
        );
        assert!(mgr.close("test.term", &snap.id, true).unwrap());
    }

    #[tokio::test]
    async fn terminal_manager_enforces_module_ownership() {
        let mgr = TerminalManager::new();
        let snap = mgr
            .spawn(
                "owner.a",
                TermSpawnOptions {
                    command: Some("echo SECRET".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let err = mgr.snapshot("other.b", &snap.id, None).unwrap_err();
        assert!(matches!(err, CoreError::AccessDenied { .. }));
        let _ = mgr.wait("owner.a", &snap.id, 5_000).await;
        mgr.cleanup_module("owner.a");
        assert!(mgr.list("owner.a").is_empty());
    }
}
