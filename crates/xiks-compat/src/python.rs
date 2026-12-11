use crate::bridge::{BridgeDriver, BridgeTransport};
use crate::hikka::hikka_to_manifest;
use crate::protocol::{CompatDialect, HostToWorker, WorkerToHost};
use async_trait::async_trait;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, mpsc};
use xiks_core::{CoreError, DynamicModuleLoader, ModuleDriver, Result};

pub const EMBEDDED_WORKER_SCRIPT: &str = include_str!("../python/xiks_worker.py");

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PythonModuleMeta {
    pub requires: Vec<String>,
    pub developer: Option<String>,
    pub scope: Vec<String>,
}

/// Inspect `# requires:`, `# meta developer:`, and `# scope:` headers from Python source without executing it.
pub fn parse_python_metadata(source: &str) -> PythonModuleMeta {
    let mut meta = PythonModuleMeta::default();
    let mut seen_reqs = BTreeSet::new();

    for line in source.lines().take(80) {
        let trimmed = line.trim();
        let Some(comment) = trimmed.strip_prefix('#').map(str::trim) else {
            continue;
        };

        if let Some(reqs_raw) = comment.strip_prefix("requires:") {
            for token in reqs_raw.split_whitespace() {
                let pkg = token.trim().trim_matches(',');
                if is_safe_pip_spec(pkg) && seen_reqs.insert(pkg.to_string()) {
                    meta.requires.push(pkg.to_string());
                }
            }
        } else if let Some(dev_raw) = comment.strip_prefix("meta developer:") {
            let val = dev_raw.trim();
            if !val.is_empty() {
                meta.developer = Some(val.to_string());
            }
        } else if let Some(scope_raw) = comment.strip_prefix("scope:") {
            for token in scope_raw.split_whitespace() {
                let s = token.trim().trim_matches(',');
                if !s.is_empty() {
                    meta.scope.push(s.to_string());
                }
            }
        }
    }
    meta
}

fn is_safe_pip_spec(spec: &str) -> bool {
    !spec.is_empty()
        && !spec.starts_with('-')
        && spec.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    '_' | '-' | '.' | '[' | ']' | '<' | '>' | '=' | '!' | '~' | ','
                )
        })
}

/// Configuration for the out-of-process Python / Hikka compatibility runtime.
#[derive(Debug, Clone)]
pub struct PythonRuntimeConfig {
    pub data_dir: PathBuf,
    pub python_override: Option<PathBuf>,
    pub auto_install_deps: bool,
    pub load_timeout: Duration,
}

impl PythonRuntimeConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            python_override: std::env::var_os("XIKS_PYTHON").map(PathBuf::from),
            auto_install_deps: true,
            load_timeout: Duration::from_secs(20),
        }
    }

    pub fn worker_script_path(&self) -> PathBuf {
        self.data_dir.join("py_worker").join("xiks_worker.py")
    }

    pub fn venv_dir(&self) -> PathBuf {
        self.data_dir.join("py_venv")
    }

    pub fn venv_python_path(&self) -> PathBuf {
        if cfg!(windows) {
            self.venv_dir().join("Scripts").join("python.exe")
        } else {
            self.venv_dir().join("bin").join("python3")
        }
    }
}

/// Locate a usable Python 3 interpreter, avoiding the Windows Store stub in `WindowsApps`.
pub fn detect_system_python(override_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = override_path
        && p.exists()
    {
        return Some(p.to_path_buf());
    }

    #[cfg(windows)]
    {
        if let Ok(output) = std::process::Command::new("py")
            .args(["-3", "-c", "import sys; print(sys.executable)"])
            .output()
            && output.status.success()
        {
            let path_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !path_str.is_empty() {
                let candidate = PathBuf::from(path_str);
                if candidate.exists() {
                    return Some(candidate);
                }
            }
        }

        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            let py_root = PathBuf::from(local_app_data)
                .join("Programs")
                .join("Python");
            if let Ok(entries) = std::fs::read_dir(py_root) {
                let mut candidates: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path().join("python.exe"))
                    .filter(|p| p.exists())
                    .collect();
                candidates.sort();
                if let Some(latest) = candidates.pop() {
                    return Some(latest);
                }
            }
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        let names: &[&str] = if cfg!(windows) {
            &["python3.exe", "python.exe"]
        } else {
            &["python3", "python"]
        };
        for dir in std::env::split_paths(&path_var) {
            let dir_str = dir.to_string_lossy().to_lowercase();
            if dir_str.contains("windowsapps") {
                continue;
            }
            for bin in names {
                let candidate = dir.join(bin);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

pub fn detect_uv_binary() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "uv.exe" } else { "uv" };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// NDJSON subprocess transport connected to `xiks_worker.py` over stdin/stdout pipes.
pub struct StdioBridgeTransport {
    stdin: Arc<Mutex<ChildStdin>>,
    rx: Mutex<mpsc::UnboundedReceiver<WorkerToHost>>,
    child: Mutex<Option<Child>>,
}

impl StdioBridgeTransport {
    pub fn spawn(python_exe: &Path, worker_script: &Path) -> Result<Arc<Self>> {
        let mut cmd = Command::new(python_exe);
        cmd.arg("-u")
            .arg(worker_script)
            .env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONUNBUFFERED", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| CoreError::Plugin {
            module_id: "xiks-compat".into(),
            message: format!(
                "failed to spawn python worker ({}): {e}",
                python_exe.display()
            ),
        })?;

        let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or_else(|| {
            CoreError::Plugin {
                module_id: "xiks-compat".into(),
                message: "python worker stdin pipe unavailable".into(),
            }
        })?));
        let stdout = child.stdout.take().ok_or_else(|| CoreError::Plugin {
            module_id: "xiks-compat".into(),
            message: "python worker stdout pipe unavailable".into(),
        })?;
        let stderr = child.stderr.take();

        let (tx, rx) = mpsc::unbounded_channel();
        let stdin_err_reply = Arc::clone(&stdin);

        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<WorkerToHost>(trimmed) {
                    Ok(msg) => {
                        if tx.send(msg).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, raw = %trimmed, "ignoring malformed python worker message");
                        if let Ok(raw_val) = serde_json::from_str::<serde_json::Value>(trimmed)
                            && let Some(call_id) = raw_val.get("call_id").and_then(|v| v.as_u64())
                        {
                            let reply = HostToWorker::HostReply {
                                call_id,
                                ok: false,
                                payload: serde_json::Value::String(format!(
                                    "malformed host_call JSON: {err}"
                                )),
                            };
                            if let Ok(mut raw_reply) = serde_json::to_string(&reply) {
                                raw_reply.push('\n');
                                let mut s = stdin_err_reply.lock().await;
                                let _ = s.write_all(raw_reply.as_bytes()).await;
                                let _ = s.flush().await;
                            }
                        }
                    }
                }
            }
        });

        if let Some(stderr) = stderr {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.trim().is_empty() {
                        tracing::debug!(target: "xiks_python_worker", "{line}");
                    }
                }
            });
        }

        Ok(Arc::new(Self {
            stdin,
            rx: Mutex::new(rx),
            child: Mutex::new(Some(child)),
        }))
    }
}

#[async_trait]
impl BridgeTransport for StdioBridgeTransport {
    async fn send(&self, msg: HostToWorker) -> Result<()> {
        let mut line = serde_json::to_string(&msg)?;
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| CoreError::Plugin {
                module_id: "xiks-compat".into(),
                message: format!("failed to write to python worker: {e}"),
            })?;
        stdin.flush().await.map_err(|e| CoreError::Plugin {
            module_id: "xiks-compat".into(),
            message: format!("failed to flush python worker stdin: {e}"),
        })?;
        Ok(())
    }

    async fn recv(&self) -> Option<WorkerToHost> {
        self.rx.lock().await.recv().await
    }

    async fn shutdown(&self) -> Result<()> {
        let child_opt = self.child.lock().await.take();
        if let Some(mut child) = child_opt {
            let wait_res = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            if wait_res.is_err() {
                let _ = child.kill().await;
            }
        }
        Ok(())
    }
}

/// Runtime manager & `DynamicModuleLoader` for external `.py` Hikka / FTG / Pyrogram modules.
pub struct PythonPluginLoader {
    config: PythonRuntimeConfig,
    install_lock: Mutex<()>,
}

impl PythonPluginLoader {
    pub fn new(config: PythonRuntimeConfig) -> Self {
        Self {
            config,
            install_lock: Mutex::new(()),
        }
    }

    pub fn config(&self) -> &PythonRuntimeConfig {
        &self.config
    }

    pub fn detected_python(&self) -> Option<PathBuf> {
        let venv_py = self.config.venv_python_path();
        if venv_py.exists() {
            return Some(venv_py);
        }
        detect_system_python(self.config.python_override.as_deref())
    }

    fn materialize_worker_script(&self) -> Result<PathBuf> {
        let path = self.config.worker_script_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| CoreError::Plugin {
                module_id: "xiks-compat".into(),
                message: format!("failed to prepare python worker dir: {e}"),
            })?;
        }
        let needs_write = match std::fs::read_to_string(&path) {
            Ok(existing) => existing != EMBEDDED_WORKER_SCRIPT,
            Err(_) => true,
        };
        if needs_write {
            std::fs::write(&path, EMBEDDED_WORKER_SCRIPT).map_err(|e| CoreError::Plugin {
                module_id: "xiks-compat".into(),
                message: format!("failed to write python worker script: {e}"),
            })?;
        }
        Ok(path)
    }

    async fn resolve_runtime_python(&self, requires: &[String]) -> Result<PathBuf> {
        let sys_py =
            detect_system_python(self.config.python_override.as_deref()).ok_or_else(|| {
                CoreError::Plugin {
                    module_id: "xiks-compat".into(),
                    message:
                        "Python 3 interpreter not found (set XIKS_PYTHON or install Python 3.10+)"
                            .into(),
                }
            })?;

        let venv_py = self.config.venv_python_path();
        if requires.is_empty() || !self.config.auto_install_deps {
            return Ok(if venv_py.exists() { venv_py } else { sys_py });
        }

        let _guard = self.install_lock.lock().await;
        if !venv_py.exists() {
            std::fs::create_dir_all(&self.config.data_dir).map_err(|e| CoreError::Plugin {
                module_id: "xiks-compat".into(),
                message: format!("failed to create data dir for py_venv: {e}"),
            })?;
            let venv_dir = self.config.venv_dir();
            if let Some(uv) = detect_uv_binary() {
                let status = Command::new(uv)
                    .arg("venv")
                    .arg("--python")
                    .arg(&sys_py)
                    .arg(&venv_dir)
                    .status()
                    .await
                    .map_err(|e| CoreError::Plugin {
                        module_id: "xiks-compat".into(),
                        message: format!("failed to run uv venv: {e}"),
                    })?;
                if !status.success() {
                    return Err(CoreError::Plugin {
                        module_id: "xiks-compat".into(),
                        message: "uv venv creation failed".into(),
                    });
                }
            } else {
                let status = Command::new(&sys_py)
                    .args(["-m", "venv"])
                    .arg(&venv_dir)
                    .status()
                    .await
                    .map_err(|e| CoreError::Plugin {
                        module_id: "xiks-compat".into(),
                        message: format!("failed to run python -m venv: {e}"),
                    })?;
                if !status.success() {
                    return Err(CoreError::Plugin {
                        module_id: "xiks-compat".into(),
                        message: "python -m venv creation failed".into(),
                    });
                }
            }
        }

        // Check marker file so unchanged `# requires:` dependencies are not reinstalled every load.
        let marker_path = self.config.venv_dir().join(".xiks_installed.json");
        let mut installed: BTreeSet<String> = std::fs::read_to_string(&marker_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let missing: Vec<String> = requires
            .iter()
            .filter(|r| !installed.contains(*r))
            .cloned()
            .collect();

        if !missing.is_empty() {
            tracing::info!(packages = ?missing, "installing Python # requires dependencies into isolated py_venv");
            let status = if let Some(uv) = detect_uv_binary() {
                Command::new(uv)
                    .arg("pip")
                    .arg("install")
                    .arg("--python")
                    .arg(&venv_py)
                    .args(&missing)
                    .status()
                    .await
            } else {
                Command::new(&venv_py)
                    .args(["-m", "pip", "install", "--disable-pip-version-check"])
                    .args(&missing)
                    .status()
                    .await
            }
            .map_err(|e| CoreError::Plugin {
                module_id: "xiks-compat".into(),
                message: format!("failed to invoke package installer for {missing:?}: {e}"),
            })?;

            if !status.success() {
                return Err(CoreError::Plugin {
                    module_id: "xiks-compat".into(),
                    message: format!("failed to install Python packages: {}", missing.join(", ")),
                });
            }

            installed.extend(missing);
            if let Ok(json) = serde_json::to_string_pretty(&installed) {
                let _ = std::fs::write(&marker_path, json);
            }
        }

        Ok(venv_py)
    }

    pub async fn inspect_file_metadata(&self, location: &str) -> Result<PythonModuleMeta> {
        let path = strip_scheme(location);
        let source = std::fs::read_to_string(path).map_err(|e| CoreError::Plugin {
            module_id: "xiks-compat".into(),
            message: format!("failed to read Python module '{}': {e}", path.display()),
        })?;
        Ok(parse_python_metadata(&source))
    }
}

fn strip_scheme(location: &str) -> &Path {
    let trimmed = location.trim();
    let raw = trimmed
        .strip_prefix("python:")
        .or_else(|| trimmed.strip_prefix("hikka:"))
        .or_else(|| trimmed.strip_prefix("pyro:"))
        .unwrap_or(trimmed);
    Path::new(raw)
}

#[async_trait]
impl DynamicModuleLoader for PythonPluginLoader {
    fn supports_location(&self, location: &str) -> bool {
        let trimmed = location.trim();
        if trimmed.starts_with("python:")
            || trimmed.starts_with("hikka:")
            || trimmed.starts_with("pyro:")
        {
            return true;
        }
        Path::new(trimmed)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
    }

    async fn load_from_location(&self, location: &str) -> Result<Arc<dyn ModuleDriver>> {
        let mod_path = strip_scheme(location);
        if !mod_path.exists() {
            return Err(CoreError::Plugin {
                module_id: location.to_string(),
                message: format!("Python module file '{}' does not exist", mod_path.display()),
            });
        }
        let abs_path = std::fs::canonicalize(mod_path).unwrap_or_else(|_| mod_path.to_path_buf());
        let meta = self.inspect_file_metadata(location).await?;
        let dialect = if location.trim().starts_with("pyro:") {
            CompatDialect::DragonPyrogram
        } else if location.trim().starts_with("hikka:") {
            CompatDialect::Hikka
        } else {
            CompatDialect::Auto
        };

        let python_exe = self.resolve_runtime_python(&meta.requires).await?;
        let worker_script = self.materialize_worker_script()?;
        let transport = StdioBridgeTransport::spawn(&python_exe, &worker_script)?;

        transport
            .send(HostToWorker::LoadModule {
                path: abs_path.to_string_lossy().to_string(),
                dialect,
            })
            .await?;

        let first = tokio::time::timeout(self.config.load_timeout, transport.recv())
            .await
            .map_err(|_| CoreError::Plugin {
                module_id: location.to_string(),
                message: "timed out waiting for python worker handshake".into(),
            })?;

        let manifest = match first {
            Some(WorkerToHost::ModuleLoaded { manifest, .. }) => manifest,
            Some(WorkerToHost::HikkaModuleLoaded { dialect, dto, .. }) => {
                hikka_to_manifest(&dto, dialect)
            }
            Some(WorkerToHost::EventAck {
                ok: false, error, ..
            }) => {
                let _ = transport.send(HostToWorker::Shutdown).await;
                let _ = transport.shutdown().await;
                return Err(CoreError::Plugin {
                    module_id: location.to_string(),
                    message: error.unwrap_or_else(|| "python worker failed to load module".into()),
                });
            }
            other => {
                let _ = transport.send(HostToWorker::Shutdown).await;
                let _ = transport.shutdown().await;
                return Err(CoreError::Plugin {
                    module_id: location.to_string(),
                    message: format!("unexpected handshake message from python worker: {other:?}"),
                });
            }
        };

        Ok(BridgeDriver::new(manifest, transport))
    }
}
