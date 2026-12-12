use crate::config::ConfigManager;
use crate::error::{CoreError, Result};
use crate::security::SecurityManager;
use crate::storage::{ModuleRecord, Storage};
use crate::telegram::TelegramGateway;
use crate::terminal::{TermSnapshot, TermSpawnOptions, TerminalManager};
use crate::ui::{PendingPrompt, PendingPromptKind, UiEngine};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use xiks_types::{
    CallbackEvent, Capability, CapabilitySet, CommandInvocation, CommandSpec, ConfigValue,
    CoreInfo, DownloadedMedia, IncomingMessage, InlineQueryEvent, InlineResultItem, ModuleManifest,
    ModuleSourceKind, PeerInfo, RichBuilder, RichText, SendOptions, SentMessage, UiOutputMode,
    UiView,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body: Option<Vec<u8>>,
    #[serde(default)]
    pub timeout_ms: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Per-invocation virtual output capture used for `--simple` and shell pipelines (`|`),
/// plus outgoing command message tracking so plugins (including WASM) inherit clean deletion/editing.
#[derive(Debug)]
pub struct IoCapture {
    pub piped: bool,
    pub simple: bool,
    written: AtomicBool,
    chunks: Mutex<Vec<RichText>>,
    outgoing_cmd: Mutex<Option<(i64, i32)>>,
}

impl IoCapture {
    pub fn new(piped: bool, simple: bool) -> Self {
        Self::new_for_command(piped, simple, None)
    }

    pub fn new_for_command(piped: bool, simple: bool, outgoing_cmd: Option<(i64, i32)>) -> Self {
        Self {
            piped,
            simple,
            written: AtomicBool::new(false),
            chunks: Mutex::new(Vec::new()),
            outgoing_cmd: Mutex::new(outgoing_cmd),
        }
    }

    pub fn take_outgoing_for_chat(&self, chat_id: i64) -> Option<i32> {
        let mut guard = self.outgoing_cmd.lock().expect("io outgoing_cmd lock");
        if let Some((cmd_chat_id, msg_id)) = *guard
            && cmd_chat_id == chat_id
            && msg_id > 0
        {
            *guard = None;
            return Some(msg_id);
        }
        None
    }

    pub fn push(&self, chunk: RichText) {
        self.written.store(true, Ordering::Relaxed);
        if !chunk.text.is_empty() {
            self.chunks.lock().expect("io capture lock").push(chunk);
        }
    }

    pub fn was_written(&self) -> bool {
        self.written.load(Ordering::Relaxed)
    }

    pub fn take_rich(&self) -> Option<RichText> {
        let mut guard = self.chunks.lock().expect("io capture lock");
        if guard.is_empty() {
            return None;
        }
        let items = std::mem::take(&mut *guard);
        let mut rb = RichBuilder::new();
        let mut ends_with_newline = true;
        for (idx, item) in items.iter().enumerate() {
            if idx > 0 && !ends_with_newline && !item.text.starts_with('\n') {
                rb.newline();
            }
            ends_with_newline = item.text.ends_with('\n');
            rb.append_rich(item);
        }
        Some(rb.build())
    }

    pub fn take_plain(&self) -> String {
        self.take_rich().map(|r| r.text).unwrap_or_default()
    }
}

/// Capability-guarded host facade passed to every module (built-in, WASM, or bridge).
#[derive(Clone)]
pub struct HostBridge {
    module_id: String,
    storage: Storage,
    config: ConfigManager,
    security: SecurityManager,
    ui: UiEngine,
    telegram: Arc<dyn TelegramGateway>,
    http: reqwest::Client,
    terminal: TerminalManager,
    registry: Option<Arc<ModuleRegistry>>,
    io_capture: Option<Arc<IoCapture>>,
}

impl HostBridge {
    #[allow(clippy::too_many_arguments)]
    pub fn for_module(
        module_id: impl Into<String>,
        storage: Storage,
        config: ConfigManager,
        security: SecurityManager,
        ui: UiEngine,
        telegram: Arc<dyn TelegramGateway>,
        http: reqwest::Client,
        terminal: TerminalManager,
        registry: Option<Arc<ModuleRegistry>>,
    ) -> Self {
        Self {
            module_id: module_id.into(),
            storage,
            config,
            security,
            ui,
            telegram,
            http,
            terminal,
            registry,
            io_capture: None,
        }
    }

    /// Return a cloned `HostBridge` bound to a per-command virtual I/O stream capture.
    pub fn with_io_capture(&self, capture: Arc<IoCapture>) -> Self {
        let mut cloned = self.clone();
        cloned.io_capture = Some(capture);
        cloned
    }

    pub fn io_capture(&self) -> Option<&Arc<IoCapture>> {
        self.io_capture.as_ref()
    }

    /// Resolve whether UI views should render in inline mode or simple text mode for this invocation.
    pub fn resolved_output_mode(&self, inv: &CommandInvocation) -> UiOutputMode {
        if inv.is_simple_requested() || self.io_capture.as_ref().is_some_and(|c| c.simple) {
            UiOutputMode::SimpleText
        } else {
            UiOutputMode::Auto
        }
    }

    /// Write formatted output to the invocation's virtual `stdout` stream.
    pub fn write_stdout(&self, content: RichText) {
        if let Some(capture) = &self.io_capture {
            capture.push(content);
        }
    }

    /// Write plain text to the invocation's virtual `stdout` stream.
    pub fn write_stdout_text(&self, text: impl Into<String>) {
        self.write_stdout(RichText::plain(text));
    }

    pub fn module_id(&self) -> &str {
        &self.module_id
    }

    pub fn core_info(&self) -> CoreInfo {
        self.config.core_info()
    }

    pub fn config_manager(&self) -> &ConfigManager {
        &self.config
    }

    pub fn security_manager(&self) -> &SecurityManager {
        &self.security
    }

    pub fn ui_engine(&self) -> &UiEngine {
        &self.ui
    }

    pub fn registry(&self) -> Result<Arc<ModuleRegistry>> {
        self.require(Capability::HostControl)?;
        self.registry.clone().ok_or_else(|| CoreError::Plugin {
            module_id: self.module_id.clone(),
            message: "registry handle is unavailable during initialization".into(),
        })
    }

    pub fn storage(&self) -> Result<&Storage> {
        self.require(Capability::HostControl)?;
        Ok(&self.storage)
    }

    pub fn storage_get_raw(&self, key: &str) -> Result<Option<String>> {
        self.require(Capability::Storage)?;
        self.storage.kv_get_raw(&self.module_id, key)
    }

    pub fn storage_set_raw(&self, key: &str, value_json: &str) -> Result<()> {
        self.require(Capability::Storage)?;
        self.storage.kv_set_raw(&self.module_id, key, value_json)
    }

    pub fn storage_delete(&self, key: &str) -> Result<bool> {
        self.require(Capability::Storage)?;
        self.storage.kv_delete(&self.module_id, key)
    }

    pub fn storage_keys(&self, prefix: Option<&str>) -> Result<Vec<String>> {
        self.require(Capability::Storage)?;
        self.storage.kv_keys(&self.module_id, prefix)
    }

    pub fn config_get(&self, key: &str) -> Result<Option<ConfigValue>> {
        self.config.get(&self.module_id, key)
    }

    pub async fn telegram_send(
        &self,
        chat_id: i64,
        content: &RichText,
        opts: SendOptions,
    ) -> Result<SentMessage> {
        self.require(Capability::TelegramSend)?;
        self.telegram
            .send_message(chat_id, content, opts, None)
            .await
    }

    pub async fn telegram_send_document(
        &self,
        chat_id: i64,
        file_name: &str,
        bytes: Vec<u8>,
        caption: &RichText,
        opts: SendOptions,
    ) -> Result<SentMessage> {
        self.require(Capability::TelegramSend)?;
        self.telegram
            .send_document(chat_id, file_name, bytes, caption, opts)
            .await
    }

    pub async fn telegram_edit(
        &self,
        chat_id: i64,
        message_id: i32,
        content: &RichText,
        opts: SendOptions,
    ) -> Result<()> {
        self.require(Capability::TelegramMutate)?;
        self.telegram
            .edit_message(chat_id, message_id, content, opts, None)
            .await
    }

    pub async fn telegram_delete(
        &self,
        chat_id: i64,
        message_ids: &[i32],
        revoke: bool,
    ) -> Result<()> {
        self.require(Capability::TelegramMutate)?;
        self.telegram
            .delete_messages(chat_id, message_ids, revoke)
            .await
    }

    pub async fn telegram_answer(
        &self,
        msg: &IncomingMessage,
        content: &RichText,
        opts: SendOptions,
    ) -> Result<SentMessage> {
        if msg.is_outgoing {
            self.require(Capability::TelegramMutate)?;
        } else {
            self.require(Capability::TelegramSend)?;
        }
        if let Some(capture) = &self.io_capture
            && capture.piped
        {
            capture.push(content.clone());
            return Ok(SentMessage {
                chat_id: msg.chat_id,
                message_id: msg.message_id,
            });
        }
        self.ui
            .answer_smart(msg.chat_id, msg.message_id, msg.is_outgoing, content, opts)
            .await
    }

    pub async fn telegram_peer_info(&self, peer_id: i64) -> Result<Option<PeerInfo>> {
        self.require(Capability::TelegramRead)?;
        self.telegram.get_peer_info(peer_id).await
    }

    pub async fn telegram_get_messages(
        &self,
        chat_id: i64,
        message_ids: &[i32],
    ) -> Result<Vec<Option<IncomingMessage>>> {
        self.require(Capability::TelegramRead)?;
        self.telegram.get_messages(chat_id, message_ids).await
    }

    pub async fn telegram_get_history(
        &self,
        chat_id: i64,
        limit: usize,
        offset_id: i32,
    ) -> Result<Vec<IncomingMessage>> {
        self.require(Capability::TelegramRead)?;
        self.telegram.get_history(chat_id, limit, offset_id).await
    }

    pub async fn telegram_resolve_username(&self, username: &str) -> Result<Option<PeerInfo>> {
        self.require(Capability::TelegramRead)?;
        self.telegram.resolve_username(username).await
    }

    pub async fn telegram_download_media(
        &self,
        chat_id: i64,
        message_id: i32,
    ) -> Result<Option<DownloadedMedia>> {
        self.require(Capability::TelegramRead)?;
        self.telegram.download_media(chat_id, message_id).await
    }

    /// Emit a `UiView` respecting companion availability, `--simple`, and shell pipelines (`|`).
    ///
    /// - When piped (`inv.piped`): renders text (unpaginated) to virtual `stdout` without sending Telegram messages.
    /// - When Companion Bot is connected & `--simple` is absent: sends interactive inline UI.
    /// - Otherwise (`--simple` or no Companion Bot): renders unpaginated styled text directly.
    pub async fn emit_view(&self, inv: &CommandInvocation, view: UiView) -> Result<String> {
        self.require(Capability::InlineUi)?;
        let is_piped = inv.piped || self.io_capture.as_ref().is_some_and(|c| c.piped);
        if is_piped {
            let rendered = self.ui.render_text_view(&view);
            if let Some(capture) = &self.io_capture {
                capture.push(rendered);
            }
            return Ok("stdout".to_string());
        }

        let mode = self.resolved_output_mode(inv);
        let owner_user_id = inv
            .message
            .sender_id
            .unwrap_or_else(|| self.core_info().owner_id);
        let reply_to = if inv.message.is_outgoing {
            None
        } else {
            Some(inv.message.message_id)
        };
        let edit_outgoing = if inv.message.is_outgoing {
            self.io_capture
                .as_ref()
                .and_then(|c| c.take_outgoing_for_chat(inv.message.chat_id))
                .or(Some(inv.message.message_id))
        } else {
            None
        };
        self.ui
            .send_view_with_mode(
                &self.module_id,
                owner_user_id,
                inv.message.chat_id,
                reply_to,
                edit_outgoing,
                view,
                mode,
            )
            .await
    }

    pub async fn ui_send_view(
        &self,
        owner_user_id: i64,
        chat_id: i64,
        reply_to: Option<i32>,
        edit_outgoing_msg_id: Option<i32>,
        view: UiView,
    ) -> Result<String> {
        self.require(Capability::InlineUi)?;
        if let Some(capture) = &self.io_capture {
            if capture.piped {
                let rendered = self.ui.render_text_view(&view);
                capture.push(rendered);
                return Ok("stdout".to_string());
            }
            let resolved_edit_outgoing =
                edit_outgoing_msg_id.or_else(|| capture.take_outgoing_for_chat(chat_id));
            if capture.simple {
                return self
                    .ui
                    .send_view_with_mode(
                        &self.module_id,
                        owner_user_id,
                        chat_id,
                        reply_to,
                        resolved_edit_outgoing,
                        view,
                        UiOutputMode::SimpleText,
                    )
                    .await;
            }
            return self
                .ui
                .send_view(
                    &self.module_id,
                    owner_user_id,
                    chat_id,
                    reply_to,
                    resolved_edit_outgoing,
                    view,
                )
                .await;
        }
        self.ui
            .send_view(
                &self.module_id,
                owner_user_id,
                chat_id,
                reply_to,
                edit_outgoing_msg_id,
                view,
            )
            .await
    }

    pub async fn ui_edit_view(&self, session_id: &str, view: UiView) -> Result<()> {
        self.require(Capability::InlineUi)?;
        self.ui.edit_view(session_id, view).await
    }

    pub async fn ui_answer_callback(
        &self,
        callback_id: &str,
        text: Option<&str>,
        alert: bool,
    ) -> Result<()> {
        self.require(Capability::InlineUi)?;
        self.ui.answer_callback(callback_id, text, alert).await
    }

    pub async fn ui_answer_inline(
        &self,
        owner_user_id: i64,
        query_id: i64,
        results: &[InlineResultItem],
        cache_time: u32,
        is_personal: bool,
    ) -> Result<()> {
        self.require(Capability::InlineUi)?;
        let compiled = self
            .ui
            .compile_inline_results(&self.module_id, owner_user_id, results);
        self.telegram
            .answer_inline_query(query_id, &compiled, cache_time, is_personal)
            .await
    }

    pub fn ui_capture_input(
        &self,
        chat_id: i64,
        user_id: i64,
        ui_session_id: &str,
        callback_id: &str,
        delete_reply: bool,
    ) -> Result<()> {
        self.require(Capability::InlineUi)?;
        if delete_reply {
            self.require(Capability::TelegramMutate)?;
        }
        self.ui.set_pending_prompt(PendingPrompt {
            user_id,
            chat_id,
            module_id: self.module_id.clone(),
            kind: PendingPromptKind::ModuleInput {
                callback_id: callback_id.to_string(),
                delete_reply,
            },
            ui_session_id: ui_session_id.to_string(),
            prompt_message_id: None,
            created_at: Instant::now(),
        });
        Ok(())
    }

    pub fn ui_cancel_input(&self, chat_id: i64, user_id: i64) -> Result<bool> {
        self.require(Capability::InlineUi)?;
        Ok(self
            .ui
            .clear_pending_prompt(chat_id, user_id, &self.module_id))
    }

    pub fn ui_has_input_capture(&self, chat_id: i64, user_id: i64) -> Result<bool> {
        self.require(Capability::InlineUi)?;
        Ok(self
            .ui
            .has_pending_prompt(chat_id, user_id, &self.module_id))
    }

    pub fn term_spawn(&self, opts: TermSpawnOptions) -> Result<TermSnapshot> {
        self.require(Capability::HostControl)?;
        self.terminal.spawn(&self.module_id, opts)
    }

    pub fn term_snapshot(&self, term_id: &str, max_lines: Option<usize>) -> Result<TermSnapshot> {
        self.require(Capability::HostControl)?;
        self.terminal.snapshot(&self.module_id, term_id, max_lines)
    }

    pub fn term_scrollback(&self, term_id: &str, max_bytes: Option<usize>) -> Result<String> {
        self.require(Capability::HostControl)?;
        self.terminal
            .scrollback(&self.module_id, term_id, max_bytes)
    }

    pub fn term_write(&self, term_id: &str, data: &[u8]) -> Result<()> {
        self.require(Capability::HostControl)?;
        self.terminal.write(&self.module_id, term_id, data)
    }

    pub fn term_signal(&self, term_id: &str, signal: &str) -> Result<()> {
        self.require(Capability::HostControl)?;
        self.terminal.signal(&self.module_id, term_id, signal)
    }

    pub fn term_resize(&self, term_id: &str, cols: u16, rows: u16) -> Result<()> {
        self.require(Capability::HostControl)?;
        self.terminal.resize(&self.module_id, term_id, cols, rows)
    }

    pub async fn term_wait(&self, term_id: &str, timeout_ms: u32) -> Result<TermSnapshot> {
        self.require(Capability::HostControl)?;
        self.terminal
            .wait(&self.module_id, term_id, timeout_ms)
            .await
    }

    pub fn term_close(&self, term_id: &str, kill_running: bool) -> Result<bool> {
        self.require(Capability::HostControl)?;
        self.terminal.close(&self.module_id, term_id, kill_running)
    }

    pub fn term_list(&self) -> Result<Vec<TermSnapshot>> {
        self.require(Capability::HostControl)?;
        Ok(self.terminal.list(&self.module_id))
    }

    pub fn term_bind_ui(&self, term_id: &str, ui_session_id: String) -> Result<()> {
        self.require(Capability::HostControl)?;
        self.require(Capability::InlineUi)?;
        self.terminal
            .bind_ui(&self.module_id, term_id, ui_session_id, self.clone())
    }

    pub async fn http_fetch(&self, req: HttpRequest) -> Result<HttpResponse> {
        self.require(Capability::Network)?;
        let method = req
            .method
            .parse::<reqwest::Method>()
            .map_err(|e| CoreError::Http(format!("invalid method '{}': {e}", req.method)))?;
        let mut builder = self.http.request(method, &req.url);
        for (name, val) in &req.headers {
            builder = builder.header(name, val);
        }
        if let Some(body) = req.body {
            builder = builder.body(body);
        }
        if let Some(ms) = req.timeout_ms {
            builder = builder.timeout(Duration::from_millis(ms as u64));
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| CoreError::Http(e.to_string()))?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_string()))
            .collect();
        let body = resp
            .bytes()
            .await
            .map_err(|e| CoreError::Http(e.to_string()))?
            .to_vec();
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }

    fn require(&self, cap: Capability) -> Result<()> {
        self.security.require_capability(&self.module_id, cap)
    }
}

/// Unified async trait implemented by Builtin, WASM, and external bridge modules.
#[async_trait]
pub trait ModuleDriver: Send + Sync {
    fn manifest(&self) -> &ModuleManifest;

    async fn on_load(&self, _host: &HostBridge) -> Result<()> {
        Ok(())
    }

    async fn on_unload(&self, _host: &HostBridge) -> Result<()> {
        Ok(())
    }

    async fn on_config_changed(
        &self,
        _host: &HostBridge,
        _key: &str,
        _value: &ConfigValue,
    ) -> Result<()> {
        Ok(())
    }

    async fn on_command(&self, _host: &HostBridge, _inv: &CommandInvocation) -> Result<()> {
        Ok(())
    }

    async fn on_watcher(&self, _host: &HostBridge, _msg: &IncomingMessage) -> Result<()> {
        Ok(())
    }

    async fn on_callback(&self, _host: &HostBridge, _cb: &CallbackEvent) -> Result<()> {
        Ok(())
    }

    async fn on_inline_query(&self, _host: &HostBridge, _iq: &InlineQueryEvent) -> Result<()> {
        Ok(())
    }

    async fn on_tick(&self, _host: &HostBridge, _loop_name: &str) -> Result<()> {
        Ok(())
    }
}

/// Pluggable loader backend (e.g. `WasmLoader`, `CompatLoader`) for `.loadmod`.
#[async_trait]
pub trait DynamicModuleLoader: Send + Sync {
    fn supports_location(&self, location: &str) -> bool;
    async fn load_from_location(&self, location: &str) -> Result<Arc<dyn ModuleDriver>>;
}

pub struct LoadedModule {
    pub driver: Arc<dyn ModuleDriver>,
    pub host: HostBridge,
    pub location: String,
    pub enabled: bool,
    pub loop_handles: Vec<JoinHandle<()>>,
}

#[derive(Debug, Clone)]
pub struct ModuleSummary {
    pub manifest: ModuleManifest,
    pub enabled: bool,
    pub location: String,
    pub granted_caps: CapabilitySet,
}

pub struct ModuleRegistry {
    storage: Storage,
    config: ConfigManager,
    security: SecurityManager,
    ui: UiEngine,
    telegram: Arc<dyn TelegramGateway>,
    http: reqwest::Client,
    terminal: TerminalManager,
    modules: RwLock<BTreeMap<String, LoadedModule>>,
    command_index: RwLock<HashMap<String, (String, CommandSpec)>>,
    loaders: RwLock<Vec<Arc<dyn DynamicModuleLoader>>>,
    self_ref: RwLock<Option<Arc<ModuleRegistry>>>,
}

impl ModuleRegistry {
    pub fn new(
        storage: Storage,
        config: ConfigManager,
        security: SecurityManager,
        ui: UiEngine,
        telegram: Arc<dyn TelegramGateway>,
    ) -> Arc<Self> {
        let reg = Arc::new(Self {
            storage,
            config,
            security,
            ui,
            telegram,
            http: reqwest::Client::new(),
            terminal: TerminalManager::new(),
            modules: RwLock::new(BTreeMap::new()),
            command_index: RwLock::new(HashMap::new()),
            loaders: RwLock::new(Vec::new()),
            self_ref: RwLock::new(None),
        });
        *reg.self_ref.write().expect("self_ref lock") = Some(Arc::clone(&reg));
        reg
    }

    pub fn terminal(&self) -> &TerminalManager {
        &self.terminal
    }

    pub fn register_loader(&self, loader: Arc<dyn DynamicModuleLoader>) {
        self.loaders.write().expect("loaders lock").push(loader);
    }

    pub async fn load_location(
        &self,
        location: &str,
        granted_caps: Option<CapabilitySet>,
    ) -> Result<ModuleManifest> {
        self.load_location_with_options(location, granted_caps, false)
            .await
    }

    /// Load a dynamic module from `location`, optionally replacing an already-loaded
    /// module that shares the same `manifest.id` (used for `-f` / updates).
    pub async fn load_location_with_options(
        &self,
        location: &str,
        granted_caps: Option<CapabilitySet>,
        replace_existing: bool,
    ) -> Result<ModuleManifest> {
        let loader = {
            let loaders = self.loaders.read().expect("loaders lock");
            loaders
                .iter()
                .find(|l| l.supports_location(location))
                .cloned()
        }
        .ok_or_else(|| CoreError::Plugin {
            module_id: location.to_string(),
            message: "no registered plugin loader supports this file/location".into(),
        })?;

        let driver = loader.load_from_location(location).await?;
        let manifest = driver.manifest().clone();
        if replace_existing
            && self
                .modules
                .read()
                .expect("modules lock")
                .contains_key(&manifest.id)
        {
            self.unload_module(&manifest.id).await?;
        }
        self.register_module(driver, location.to_string(), granted_caps, true)
            .await?;
        Ok(manifest)
    }

    pub async fn register_module(
        &self,
        driver: Arc<dyn ModuleDriver>,
        location: String,
        granted_caps: Option<CapabilitySet>,
        enabled: bool,
    ) -> Result<()> {
        let manifest = driver.manifest().clone();
        let id = manifest.id.clone();
        if self.modules.read().expect("modules lock").contains_key(&id) {
            return Err(CoreError::ModuleAlreadyLoaded(id));
        }

        let caps = granted_caps.unwrap_or_else(|| manifest.capabilities.clone());
        self.security.set_module_capabilities(&id, caps.clone());
        self.config
            .register_schema(&id, manifest.config_schema.clone());

        let registry_arc = self.self_ref.read().expect("self_ref lock").clone();
        let host = HostBridge::for_module(
            &id,
            self.storage.clone(),
            self.config.clone(),
            self.security.clone(),
            self.ui.clone(),
            Arc::clone(&self.telegram),
            self.http.clone(),
            self.terminal.clone(),
            registry_arc,
        );

        if enabled {
            driver.on_load(&host).await?;
        }

        if manifest.source_kind != ModuleSourceKind::Builtin {
            self.storage.upsert_module_record(&ModuleRecord {
                module_id: id.clone(),
                source_kind: manifest.source_kind,
                location: location.clone(),
                enabled,
                granted_caps: caps,
            })?;
        }

        let mut loop_handles = Vec::new();
        if enabled {
            for loop_spec in &manifest.loops {
                if loop_spec.autostart && loop_spec.interval_secs > 0 {
                    let drv = Arc::clone(&driver);
                    let h = host.clone();
                    let name = loop_spec.name.clone();
                    let interval = Duration::from_secs(loop_spec.interval_secs);
                    let handle = tokio::spawn(async move {
                        let mut ticker = tokio::time::interval(interval);
                        ticker.tick().await;
                        loop {
                            ticker.tick().await;
                            if let Err(err) = drv.on_tick(&h, &name).await {
                                tracing::warn!(module = %h.module_id(), loop_name = %name, error = %err, "module loop tick failed");
                            }
                        }
                    });
                    loop_handles.push(handle);
                }
            }
        }

        {
            let mut idx = self.command_index.write().expect("cmd idx lock");
            if enabled {
                for cmd in &manifest.commands {
                    idx.insert(cmd.name.to_lowercase(), (id.clone(), cmd.clone()));
                    for alias in &cmd.aliases {
                        idx.entry(alias.to_lowercase())
                            .or_insert_with(|| (id.clone(), cmd.clone()));
                    }
                }
            }
        }

        self.modules.write().expect("modules lock").insert(
            id,
            LoadedModule {
                driver,
                host,
                location,
                enabled,
                loop_handles,
            },
        );
        Ok(())
    }

    pub async fn unload_module(&self, module_id: &str) -> Result<()> {
        let removed = self
            .modules
            .write()
            .expect("modules lock")
            .remove(module_id)
            .ok_or_else(|| CoreError::UnknownModule(module_id.to_string()))?;

        for handle in removed.loop_handles {
            handle.abort();
        }
        {
            let mut idx = self.command_index.write().expect("cmd idx lock");
            idx.retain(|_, (owner, _)| owner != module_id);
        }
        self.terminal.cleanup_module(module_id);
        self.config.unregister_schema(module_id);
        let _ = self.storage.delete_module_record(module_id);
        removed.driver.on_unload(&removed.host).await
    }

    pub async fn reload_module(&self, module_id: &str) -> Result<ModuleManifest> {
        let (location, caps) = {
            let guard = self.modules.read().expect("modules lock");
            let loaded = guard
                .get(module_id)
                .ok_or_else(|| CoreError::UnknownModule(module_id.to_string()))?;
            (
                loaded.location.clone(),
                self.security.module_capabilities(module_id),
            )
        };
        if location == "builtin" {
            return Err(CoreError::Plugin {
                module_id: module_id.to_string(),
                message: "builtin modules cannot be hot-reloaded from disk".into(),
            });
        }
        self.unload_module(module_id).await?;
        self.load_location(&location, Some(caps)).await
    }

    pub fn set_enabled(&self, module_id: &str, enabled: bool) -> Result<()> {
        let mut guard = self.modules.write().expect("modules lock");
        let loaded = guard
            .get_mut(module_id)
            .ok_or_else(|| CoreError::UnknownModule(module_id.to_string()))?;
        loaded.enabled = enabled;
        let manifest = loaded.driver.manifest().clone();
        drop(guard);

        let mut idx = self.command_index.write().expect("cmd idx lock");
        idx.retain(|_, (owner, _)| owner != module_id);
        if enabled {
            for cmd in &manifest.commands {
                idx.insert(
                    cmd.name.to_lowercase(),
                    (module_id.to_string(), cmd.clone()),
                );
                for alias in &cmd.aliases {
                    idx.entry(alias.to_lowercase())
                        .or_insert_with(|| (module_id.to_string(), cmd.clone()));
                }
            }
        }
        if manifest.source_kind != ModuleSourceKind::Builtin {
            let caps = self.security.module_capabilities(module_id);
            let location = self
                .modules
                .read()
                .expect("modules lock")
                .get(module_id)
                .map(|m| m.location.clone())
                .unwrap_or_default();
            self.storage.upsert_module_record(&ModuleRecord {
                module_id: module_id.to_string(),
                source_kind: manifest.source_kind,
                location,
                enabled,
                granted_caps: caps,
            })?;
        }
        Ok(())
    }

    pub fn resolve_command(&self, name_or_alias: &str) -> Option<(String, CommandSpec)> {
        self.command_index
            .read()
            .expect("cmd idx lock")
            .get(&name_or_alias.to_lowercase())
            .cloned()
    }

    pub fn module_handle(&self, module_id: &str) -> Option<(Arc<dyn ModuleDriver>, HostBridge)> {
        let guard = self.modules.read().expect("modules lock");
        let m = guard.get(module_id)?;
        if !m.enabled {
            return None;
        }
        Some((Arc::clone(&m.driver), m.host.clone()))
    }

    pub fn list_modules(&self) -> Vec<ModuleSummary> {
        let guard = self.modules.read().expect("modules lock");
        guard
            .values()
            .map(|m| {
                let manifest = m.driver.manifest().clone();
                let granted_caps = self.security.module_capabilities(&manifest.id);
                ModuleSummary {
                    manifest,
                    enabled: m.enabled,
                    location: m.location.clone(),
                    granted_caps,
                }
            })
            .collect()
    }

    pub fn active_modules(&self) -> Vec<(Arc<dyn ModuleDriver>, HostBridge)> {
        let guard = self.modules.read().expect("modules lock");
        guard
            .values()
            .filter(|m| m.enabled)
            .map(|m| (Arc::clone(&m.driver), m.host.clone()))
            .collect()
    }

    pub async fn notify_config_changed(
        &self,
        module_id: &str,
        key: &str,
        value: &ConfigValue,
    ) -> Result<()> {
        if let Some((driver, host)) = self.module_handle(module_id) {
            driver.on_config_changed(&host, key, value).await?;
        }
        Ok(())
    }
}
