use async_trait::async_trait;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;
use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};
use xiks_core::{
    CoreError, DynamicModuleLoader, HostBridge, HttpRequest, ModuleDriver, Result, TermSnapshot,
    TermSpawnOptions,
};
use xiks_types::{
    CallbackEvent, CommandInvocation, ConfigValue, IncomingMessage, InlineQueryEvent,
    InlineResultItem, ModuleManifest, ModuleSourceKind, SendOptions, UiView, parse_telegram_html,
};

mod bindings {
    wasmtime::component::bindgen!({
        world: "plugin",
        path: "../../wit",
        imports: { default: async },
        exports: { default: async },
    });
}

use bindings::Plugin;
use bindings::xiks::plugin::host as wit_host;
use bindings::xiks::plugin::types as wit_types;

const DEFAULT_CALL_FUEL: u64 = 50_000_000;
const MAX_PLUGIN_MEMORY_BYTES: usize = 64 * 1024 * 1024;

struct PluginState {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
    module_id: String,
    host: Option<HostBridge>,
}

impl WasiView for PluginState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl PluginState {
    fn require_host(&self) -> std::result::Result<&HostBridge, wit_types::PluginError> {
        self.host.as_ref().ok_or_else(|| wit_types::PluginError {
            code: "host_unavailable".into(),
            message: "host bridge is not attached during manifest inspection".into(),
        })
    }
}

fn map_core_err(err: CoreError) -> wit_types::PluginError {
    let code = match &err {
        CoreError::MissingCapability { .. } => "missing_capability",
        CoreError::AccessDenied { .. } => "access_denied",
        CoreError::Validation(_) => "validation",
        CoreError::Storage(_) => "storage",
        CoreError::Serde(_) => "serde",
        CoreError::Http(_) => "http",
        CoreError::Telegram(_) => "telegram",
        CoreError::Ui(_) => "ui",
        _ => "core_error",
    };
    wit_types::PluginError {
        code: code.into(),
        message: err.to_string(),
    }
}

impl wit_types::Host for PluginState {}

impl wit_host::Host for PluginState {
    async fn log(&mut self, level: wit_types::LogLevel, message: String) {
        let mid = self.module_id.as_str();
        match level {
            wit_types::LogLevel::Trace => tracing::trace!(module = %mid, "{message}"),
            wit_types::LogLevel::Debug => tracing::debug!(module = %mid, "{message}"),
            wit_types::LogLevel::Info => tracing::info!(module = %mid, "{message}"),
            wit_types::LogLevel::Warn => tracing::warn!(module = %mid, "{message}"),
            wit_types::LogLevel::Error => tracing::error!(module = %mid, "{message}"),
        }
    }

    async fn storage_get(
        &mut self,
        key: String,
    ) -> std::result::Result<Option<String>, wit_types::PluginError> {
        let host = self.require_host()?;
        host.storage_get_raw(&key).map_err(map_core_err)
    }

    async fn storage_set(
        &mut self,
        key: String,
        value_json: String,
    ) -> std::result::Result<(), wit_types::PluginError> {
        let host = self.require_host()?;
        host.storage_set_raw(&key, &value_json)
            .map_err(map_core_err)
    }

    async fn storage_delete(
        &mut self,
        key: String,
    ) -> std::result::Result<bool, wit_types::PluginError> {
        let host = self.require_host()?;
        host.storage_delete(&key).map_err(map_core_err)
    }

    async fn storage_keys(
        &mut self,
        prefix: Option<String>,
    ) -> std::result::Result<Vec<String>, wit_types::PluginError> {
        let host = self.require_host()?;
        host.storage_keys(prefix.as_deref()).map_err(map_core_err)
    }

    async fn config_get(
        &mut self,
        key: String,
    ) -> std::result::Result<Option<String>, wit_types::PluginError> {
        let host = self.require_host()?;
        let val = host.config_get(&key).map_err(map_core_err)?;
        val.map(|v| serde_json::to_string(&v).map_err(|e| map_core_err(CoreError::Serde(e))))
            .transpose()
    }

    async fn core_info_json(&mut self) -> String {
        match self.host.as_ref() {
            Some(h) => serde_json::to_string(&h.core_info()).unwrap_or_default(),
            None => "{}".into(),
        }
    }

    async fn telegram_send(
        &mut self,
        chat_id: i64,
        text: String,
        opts: wit_types::SendOptions,
    ) -> std::result::Result<wit_types::SentMessage, wit_types::PluginError> {
        let host = self.require_host()?.clone();
        let content = if opts.parse_html {
            parse_telegram_html(&text)
        } else {
            xiks_types::RichText::plain(text)
        };
        let send_opts = SendOptions {
            reply_to: opts.reply_to,
            parse_html: opts.parse_html,
            disable_preview: opts.disable_preview,
            silent: opts.silent,
        };
        let sent = host
            .telegram_send(chat_id, &content, send_opts)
            .await
            .map_err(map_core_err)?;
        Ok(wit_types::SentMessage {
            chat_id: sent.chat_id,
            message_id: sent.message_id,
        })
    }

    async fn telegram_edit(
        &mut self,
        chat_id: i64,
        message_id: i32,
        text: String,
        opts: wit_types::SendOptions,
    ) -> std::result::Result<(), wit_types::PluginError> {
        let host = self.require_host()?.clone();
        let content = if opts.parse_html {
            parse_telegram_html(&text)
        } else {
            xiks_types::RichText::plain(text)
        };
        let send_opts = SendOptions {
            reply_to: opts.reply_to,
            parse_html: opts.parse_html,
            disable_preview: opts.disable_preview,
            silent: opts.silent,
        };
        host.telegram_edit(chat_id, message_id, &content, send_opts)
            .await
            .map_err(map_core_err)
    }

    async fn telegram_delete(
        &mut self,
        chat_id: i64,
        message_ids: Vec<i32>,
        revoke: bool,
    ) -> std::result::Result<(), wit_types::PluginError> {
        let host = self.require_host()?.clone();
        host.telegram_delete(chat_id, &message_ids, revoke)
            .await
            .map_err(map_core_err)
    }

    async fn ui_send_view(
        &mut self,
        chat_id: i64,
        reply_to: Option<i32>,
        view_json: String,
    ) -> std::result::Result<String, wit_types::PluginError> {
        let host = self.require_host()?.clone();
        let view: UiView =
            serde_json::from_str(&view_json).map_err(|e| map_core_err(CoreError::Serde(e)))?;
        let owner_id = host.core_info().owner_id;
        host.ui_send_view(owner_id, chat_id, reply_to, None, view)
            .await
            .map_err(map_core_err)
    }

    async fn ui_edit_view(
        &mut self,
        session_id: String,
        view_json: String,
    ) -> std::result::Result<(), wit_types::PluginError> {
        let host = self.require_host()?.clone();
        let view: UiView =
            serde_json::from_str(&view_json).map_err(|e| map_core_err(CoreError::Serde(e)))?;
        host.ui_edit_view(&session_id, view)
            .await
            .map_err(map_core_err)
    }

    async fn ui_answer_callback(
        &mut self,
        callback_id: String,
        text: Option<String>,
        alert: bool,
    ) -> std::result::Result<(), wit_types::PluginError> {
        let host = self.require_host()?.clone();
        host.ui_answer_callback(&callback_id, text.as_deref(), alert)
            .await
            .map_err(map_core_err)
    }

    async fn ui_answer_inline(
        &mut self,
        query_id: i64,
        results_json: String,
        cache_time: u32,
        is_personal: bool,
    ) -> std::result::Result<(), wit_types::PluginError> {
        let host = self.require_host()?.clone();
        let items: Vec<InlineResultItem> =
            serde_json::from_str(&results_json).map_err(|e| map_core_err(CoreError::Serde(e)))?;
        let owner_id = host.core_info().owner_id;
        host.ui_answer_inline(owner_id, query_id, &items, cache_time, is_personal)
            .await
            .map_err(map_core_err)
    }

    async fn http_fetch(
        &mut self,
        req: wit_types::HttpRequest,
    ) -> std::result::Result<wit_types::HttpResponse, wit_types::PluginError> {
        let host = self.require_host()?.clone();
        let resp = host
            .http_fetch(HttpRequest {
                method: req.method,
                url: req.url,
                headers: req.headers.into_iter().map(|h| (h.name, h.value)).collect(),
                body: req.body,
                timeout_ms: req.timeout_ms,
            })
            .await
            .map_err(map_core_err)?;
        Ok(wit_types::HttpResponse {
            status: resp.status,
            headers: resp
                .headers
                .into_iter()
                .map(|(name, value)| wit_types::HttpHeader { name, value })
                .collect(),
            body: resp.body,
        })
    }

    async fn io_write(&mut self, text: String, parse_html: bool) {
        let Some(host) = self.host.as_ref() else {
            return;
        };
        let content = if parse_html {
            parse_telegram_html(&text)
        } else {
            xiks_types::RichText::plain(text)
        };
        host.write_stdout(content);
    }

    async fn telegram_send_document(
        &mut self,
        chat_id: i64,
        file_name: String,
        data: Vec<u8>,
        caption: Option<String>,
        opts: wit_types::SendOptions,
    ) -> std::result::Result<wit_types::SentMessage, wit_types::PluginError> {
        let host = self.require_host()?.clone();
        let cap = caption
            .map(|c| {
                if opts.parse_html {
                    parse_telegram_html(&c)
                } else {
                    xiks_types::RichText::plain(c)
                }
            })
            .unwrap_or_else(|| xiks_types::RichText::plain(""));
        let send_opts = SendOptions {
            reply_to: opts.reply_to,
            parse_html: opts.parse_html,
            disable_preview: opts.disable_preview,
            silent: opts.silent,
        };
        let sent = host
            .telegram_send_document(chat_id, &file_name, data, &cap, send_opts)
            .await
            .map_err(map_core_err)?;
        Ok(wit_types::SentMessage {
            chat_id: sent.chat_id,
            message_id: sent.message_id,
        })
    }

    async fn ui_capture_input(
        &mut self,
        chat_id: i64,
        user_id: i64,
        ui_session_id: String,
        callback_id: String,
        delete_reply: bool,
    ) -> std::result::Result<(), wit_types::PluginError> {
        let host = self.require_host()?;
        host.ui_capture_input(chat_id, user_id, &ui_session_id, &callback_id, delete_reply)
            .map_err(map_core_err)
    }

    async fn ui_cancel_input(
        &mut self,
        chat_id: i64,
        user_id: i64,
    ) -> std::result::Result<bool, wit_types::PluginError> {
        let host = self.require_host()?;
        host.ui_cancel_input(chat_id, user_id).map_err(map_core_err)
    }

    async fn ui_has_input_capture(
        &mut self,
        chat_id: i64,
        user_id: i64,
    ) -> std::result::Result<bool, wit_types::PluginError> {
        let host = self.require_host()?;
        host.ui_has_input_capture(chat_id, user_id)
            .map_err(map_core_err)
    }

    async fn term_spawn(
        &mut self,
        opts: wit_types::TermSpawnOptions,
    ) -> std::result::Result<wit_types::TermSnapshot, wit_types::PluginError> {
        let host = self.require_host()?;
        let snap = host
            .term_spawn(TermSpawnOptions {
                command: opts.command,
                shell: opts.shell,
                cwd: opts.cwd,
                cols: opts.cols,
                rows: opts.rows,
            })
            .map_err(map_core_err)?;
        Ok(to_wit_term_snapshot(snap))
    }

    async fn term_snapshot_get(
        &mut self,
        term_id: String,
        max_lines: Option<u32>,
    ) -> std::result::Result<wit_types::TermSnapshot, wit_types::PluginError> {
        let host = self.require_host()?;
        let snap = host
            .term_snapshot(&term_id, max_lines.map(|n| n as usize))
            .map_err(map_core_err)?;
        Ok(to_wit_term_snapshot(snap))
    }

    async fn term_scrollback(
        &mut self,
        term_id: String,
        max_bytes: Option<u32>,
    ) -> std::result::Result<String, wit_types::PluginError> {
        let host = self.require_host()?;
        host.term_scrollback(&term_id, max_bytes.map(|n| n as usize))
            .map_err(map_core_err)
    }

    async fn term_write(
        &mut self,
        term_id: String,
        data: Vec<u8>,
    ) -> std::result::Result<(), wit_types::PluginError> {
        let host = self.require_host()?;
        host.term_write(&term_id, &data).map_err(map_core_err)
    }

    async fn term_signal(
        &mut self,
        term_id: String,
        signal: String,
    ) -> std::result::Result<(), wit_types::PluginError> {
        let host = self.require_host()?;
        host.term_signal(&term_id, &signal).map_err(map_core_err)
    }

    async fn term_resize(
        &mut self,
        term_id: String,
        cols: u16,
        rows: u16,
    ) -> std::result::Result<(), wit_types::PluginError> {
        let host = self.require_host()?;
        host.term_resize(&term_id, cols, rows).map_err(map_core_err)
    }

    async fn term_wait(
        &mut self,
        term_id: String,
        timeout_ms: u32,
    ) -> std::result::Result<wit_types::TermSnapshot, wit_types::PluginError> {
        let host = self.require_host()?.clone();
        let snap = host
            .term_wait(&term_id, timeout_ms)
            .await
            .map_err(map_core_err)?;
        Ok(to_wit_term_snapshot(snap))
    }

    async fn term_close(
        &mut self,
        term_id: String,
        kill_running: bool,
    ) -> std::result::Result<bool, wit_types::PluginError> {
        let host = self.require_host()?;
        host.term_close(&term_id, kill_running)
            .map_err(map_core_err)
    }

    async fn term_list(
        &mut self,
    ) -> std::result::Result<Vec<wit_types::TermSnapshot>, wit_types::PluginError> {
        let host = self.require_host()?;
        let list = host.term_list().map_err(map_core_err)?;
        Ok(list.into_iter().map(to_wit_term_snapshot).collect())
    }

    async fn term_bind_ui(
        &mut self,
        term_id: String,
        ui_session_id: String,
    ) -> std::result::Result<(), wit_types::PluginError> {
        let host = self.require_host()?;
        host.term_bind_ui(&term_id, ui_session_id)
            .map_err(map_core_err)
    }
}

fn to_wit_term_snapshot(snap: TermSnapshot) -> wit_types::TermSnapshot {
    wit_types::TermSnapshot {
        id: snap.id,
        shell: snap.shell,
        cwd: snap.cwd,
        command: snap.command,
        running: snap.running,
        exit_code: snap.exit_code,
        cols: snap.cols,
        rows: snap.rows,
        screen: snap.screen,
        scrollback_lines: snap.scrollback_lines,
        pid: snap.pid,
        seq: snap.seq,
        elapsed_ms: snap.elapsed_ms,
    }
}

struct WasmInstance {
    store: Store<PluginState>,
    bindings: Plugin,
}

/// Sandboxed WebAssembly Component Model plugin driver backed by `wasmtime`.
pub struct WasmDriver {
    manifest: ModuleManifest,
    inner: Mutex<WasmInstance>,
}

/// Shared Wasmtime engine + linker configured for Xiks Component Model plugins.
pub struct WasmRuntime {
    engine: Engine,
    linker: Linker<PluginState>,
}

impl WasmRuntime {
    pub fn new() -> Result<Self> {
        let mut config = Config::new();
        config.wasm_component_model(true);
        config.consume_fuel(true);
        let engine = Engine::new(&config).map_err(|e| CoreError::Plugin {
            module_id: "xiks-wasm".into(),
            message: format!("failed to initialize wasmtime engine: {e}"),
        })?;

        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(|e| CoreError::Plugin {
            module_id: "xiks-wasm".into(),
            message: format!("failed to link WASI p2: {e}"),
        })?;
        Plugin::add_to_linker::<_, wasmtime::component::HasSelf<PluginState>>(&mut linker, |s| s)
            .map_err(|e| CoreError::Plugin {
            module_id: "xiks-wasm".into(),
            message: format!("failed to link xiks:plugin host interface: {e}"),
        })?;

        Ok(Self { engine, linker })
    }

    pub async fn load_bytes(&self, bytes: &[u8]) -> Result<Arc<WasmDriver>> {
        let component =
            Component::from_binary(&self.engine, bytes).map_err(|e| CoreError::Plugin {
                module_id: "wasm".into(),
                message: format!("invalid wasm component binary: {e}"),
            })?;
        self.instantiate_component(component, "wasm").await
    }

    pub async fn load_file(&self, path: impl AsRef<Path>) -> Result<Arc<WasmDriver>> {
        let path_ref = path.as_ref();
        let component =
            Component::from_file(&self.engine, path_ref).map_err(|e| CoreError::Plugin {
                module_id: path_ref.display().to_string(),
                message: format!("failed to load wasm component: {e}"),
            })?;
        self.instantiate_component(component, &path_ref.display().to_string())
            .await
    }

    async fn instantiate_component(
        &self,
        component: Component,
        label: &str,
    ) -> Result<Arc<WasmDriver>> {
        let wasi = WasiCtxBuilder::new().build();
        let limits = StoreLimitsBuilder::new()
            .memory_size(MAX_PLUGIN_MEMORY_BYTES)
            .instances(16)
            .build();

        let state = PluginState {
            wasi,
            table: ResourceTable::new(),
            limits,
            module_id: label.to_string(),
            host: None,
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|s| &mut s.limits);
        store
            .set_fuel(DEFAULT_CALL_FUEL)
            .map_err(|e| CoreError::Plugin {
                module_id: label.into(),
                message: e.to_string(),
            })?;

        let bindings = Plugin::instantiate_async(&mut store, &component, &self.linker)
            .await
            .map_err(|e| CoreError::Plugin {
                module_id: label.into(),
                message: format!("component instantiation failed: {e}"),
            })?;

        let manifest_raw =
            bindings
                .call_manifest_json(&mut store)
                .await
                .map_err(|e| CoreError::Plugin {
                    module_id: label.into(),
                    message: format!("manifest-json call trapped: {e}"),
                })?;

        let mut manifest: ModuleManifest =
            serde_json::from_str(&manifest_raw).map_err(CoreError::Serde)?;
        manifest.source_kind = ModuleSourceKind::Wasm;
        store.data_mut().module_id = manifest.id.clone();

        Ok(Arc::new(WasmDriver {
            manifest,
            inner: Mutex::new(WasmInstance { store, bindings }),
        }))
    }
}

pub struct WasmPluginLoader {
    runtime: Arc<WasmRuntime>,
}

impl WasmPluginLoader {
    pub fn new(runtime: Arc<WasmRuntime>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl DynamicModuleLoader for WasmPluginLoader {
    fn supports_location(&self, location: &str) -> bool {
        location.to_ascii_lowercase().ends_with(".wasm")
    }

    async fn load_from_location(&self, location: &str) -> Result<Arc<dyn ModuleDriver>> {
        let driver = self.runtime.load_file(location).await?;
        Ok(driver)
    }
}

impl WasmDriver {
    async fn prepare_instance(
        &self,
        host: &HostBridge,
    ) -> tokio::sync::MutexGuard<'_, WasmInstance> {
        let mut inner = self.inner.lock().await;
        inner.store.data_mut().host = Some(host.clone());
        let _ = inner.store.set_fuel(DEFAULT_CALL_FUEL);
        inner
    }

    fn map_guest_result<T>(
        &self,
        res: wasmtime::Result<std::result::Result<T, wit_types::PluginError>>,
    ) -> Result<T> {
        let inner = res.map_err(|e| CoreError::Plugin {
            module_id: self.manifest.id.clone(),
            message: format!("wasm trap: {e}"),
        })?;
        inner.map_err(|pe| CoreError::Plugin {
            module_id: self.manifest.id.clone(),
            message: format!("[{}] {}", pe.code, pe.message),
        })
    }
}

#[async_trait]
impl ModuleDriver for WasmDriver {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    async fn on_load(&self, host: &HostBridge) -> Result<()> {
        let mut inner = self.prepare_instance(host).await;
        let WasmInstance { store, bindings } = &mut *inner;
        let res = bindings.call_on_load(store).await;
        self.map_guest_result(res)
    }

    async fn on_unload(&self, host: &HostBridge) -> Result<()> {
        let mut inner = self.prepare_instance(host).await;
        let WasmInstance { store, bindings } = &mut *inner;
        let res = bindings.call_on_unload(store).await;
        self.map_guest_result(res)
    }

    async fn on_config_changed(
        &self,
        host: &HostBridge,
        key: &str,
        value: &ConfigValue,
    ) -> Result<()> {
        let json = serde_json::to_string(value)?;
        let mut inner = self.prepare_instance(host).await;
        let WasmInstance { store, bindings } = &mut *inner;
        let res = bindings.call_on_config_changed(store, key, &json).await;
        self.map_guest_result(res)
    }

    async fn on_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        let wit_inv = to_wit_command(inv)?;
        let mut inner = self.prepare_instance(host).await;
        let WasmInstance { store, bindings } = &mut *inner;
        let res = bindings.call_on_command(store, &wit_inv).await;
        self.map_guest_result(res)
    }

    async fn on_watcher(&self, host: &HostBridge, msg: &IncomingMessage) -> Result<()> {
        let wit_msg = to_wit_message(msg);
        let mut inner = self.prepare_instance(host).await;
        let WasmInstance { store, bindings } = &mut *inner;
        let res = bindings.call_on_watcher(store, &wit_msg).await;
        self.map_guest_result(res)
    }

    async fn on_callback(&self, host: &HostBridge, cb: &CallbackEvent) -> Result<()> {
        let wit_cb = wit_types::CallbackEvent {
            session_id: cb.session_id.clone(),
            callback_id: cb.callback_id.clone(),
            payload: cb.payload.clone(),
            user_id: cb.user_id,
            chat_id: cb.chat_id,
            message_id: cb.message_id,
            is_inline: cb.is_inline,
            inline_message_id: cb.inline_message_id.clone(),
        };
        let mut inner = self.prepare_instance(host).await;
        let WasmInstance { store, bindings } = &mut *inner;
        let res = bindings.call_on_callback(store, &wit_cb).await;
        self.map_guest_result(res)
    }

    async fn on_inline_query(&self, host: &HostBridge, iq: &InlineQueryEvent) -> Result<()> {
        let wit_iq = wit_types::InlineQueryEvent {
            query_id: iq.query_id,
            user_id: iq.user_id,
            query: iq.query.clone(),
            offset: iq.offset.clone(),
            chat_type: iq.chat_type.clone(),
        };
        let mut inner = self.prepare_instance(host).await;
        let WasmInstance { store, bindings } = &mut *inner;
        let res = bindings.call_on_inline_query(store, &wit_iq).await;
        self.map_guest_result(res)
    }

    async fn on_tick(&self, host: &HostBridge, loop_name: &str) -> Result<()> {
        let mut inner = self.prepare_instance(host).await;
        let WasmInstance { store, bindings } = &mut *inner;
        let res = bindings.call_on_tick(store, loop_name).await;
        self.map_guest_result(res)
    }
}

fn to_wit_chat_kind(kind: xiks_types::ChatKind) -> wit_types::ChatKind {
    match kind {
        xiks_types::ChatKind::Private => wit_types::ChatKind::PrivateChat,
        xiks_types::ChatKind::Group => wit_types::ChatKind::Group,
        xiks_types::ChatKind::Supergroup => wit_types::ChatKind::Supergroup,
        xiks_types::ChatKind::Channel => wit_types::ChatKind::Channel,
        xiks_types::ChatKind::Bot => wit_types::ChatKind::Bot,
        xiks_types::ChatKind::Unknown => wit_types::ChatKind::Unknown,
    }
}

fn to_wit_message(msg: &IncomingMessage) -> wit_types::IncomingMessage {
    wit_types::IncomingMessage {
        chat_id: msg.chat_id,
        chat_kind: to_wit_chat_kind(msg.chat_kind),
        chat_title: msg.chat_title.clone(),
        message_id: msg.message_id,
        sender_id: msg.sender_id,
        sender_name: msg.sender_name.clone(),
        sender_username: msg.sender_username.clone(),
        is_outgoing: msg.is_outgoing,
        text: msg.text.clone(),
        reply_to_msg_id: msg.reply_to_msg_id,
        timestamp: msg.timestamp,
    }
}

fn to_wit_command(inv: &CommandInvocation) -> Result<wit_types::CommandInvocation> {
    Ok(wit_types::CommandInvocation {
        command: inv.command.clone(),
        alias_used: inv.alias_used.clone(),
        prefix_used: inv.prefix_used.clone(),
        raw_args: inv.raw_args.clone(),
        args: inv.args.clone(),
        flags_json: serde_json::to_string(&inv.flags)?,
        stdin: inv.stdin.clone(),
        simple: inv.simple,
        piped: inv.piped,
        message: to_wit_message(&inv.message),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use xiks_core::{
        CompiledButtonAction, MemoryTelegramGateway, RecordedTelegramCall, Storage, XiksCore,
    };
    use xiks_types::{ChatKind, CoreInfo};

    async fn ensure_example_notes_wasm(temp_data_dir: &std::path::Path) -> Vec<u8> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let prebuilt =
            root.join("examples/example-notes/target/wasm32-wasip2/debug/example_notes.wasm");
        if prebuilt.is_file() {
            return std::fs::read(&prebuilt).unwrap();
        }
        let crate_dir = root.join("examples/example-notes");
        xiks_core::rust_builder::build_wasm_from_dir(temp_data_dir, &crate_dir, None, None)
            .await
            .expect("failed building examples/example-notes for WASM test")
            .bytes
    }

    #[tokio::test]
    async fn loads_and_executes_compiled_wasm_notes_plugin() {
        let temp_base = std::env::temp_dir().join("xiks_wasm_notes_test");
        std::fs::create_dir_all(&temp_base).unwrap();
        let notes_bytes = ensure_example_notes_wasm(&temp_base).await;

        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 42,
                inline_bot_username: Some("xiks_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();

        let runtime = Arc::new(WasmRuntime::new().unwrap());
        core.registry
            .register_loader(Arc::new(WasmPluginLoader::new(runtime.clone())));

        let notes_path = temp_base.join("example_notes.wasm");
        std::fs::write(&notes_path, &notes_bytes).unwrap();
        let manifest = core
            .registry
            .load_location(notes_path.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(manifest.id, "example.notes");

        // Save a note via `.note` command inside WASM.
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 42,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 1,
                sender_id: Some(42),
                sender_name: Some("Owner".into()),
                sender_username: None,
                is_outgoing: true,
                text: ".note milk Buy oat milk".into(),
                reply_to_msg_id: None,
                timestamp: 100,
            })
            .await
            .unwrap();

        // Open interactive `.notes` PagedListView.
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 42,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 2,
                sender_id: Some(42),
                sender_name: Some("Owner".into()),
                sender_username: None,
                is_outgoing: true,
                text: ".notes".into(),
                reply_to_msg_id: None,
                timestamp: 101,
            })
            .await
            .unwrap();

        let token = {
            let calls = tg.calls.lock().unwrap();
            assert!(calls.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::Edit { text, .. } if text.contains("milk")
            )));
            assert!(calls.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::Delete { chat_id: 42, message_ids } if message_ids.contains(&2)
            )));
            calls
                .iter()
                .find_map(|c| match c {
                    RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                    _ => None,
                })
                .expect("expected inline notes list")
        };

        let compiled = core.ui.prepare_inline_session_result(&token).unwrap();
        assert!(compiled.content.text.contains("milk"));
        let open_btn = match &compiled.rows[0][0].action {
            CompiledButtonAction::CallbackData(d) => d.clone(),
            _ => panic!("expected callback button"),
        };

        // Click the note button -> WASM handles callback and updates inline view.
        core.dispatcher
            .dispatch_callback(CallbackEvent {
                session_id: String::new(),
                callback_id: "cb_wasm".into(),
                payload: open_btn,
                user_id: 42,
                chat_id: Some(42),
                message_id: None,
                is_inline: true,
                inline_message_id: Some("im_wasm".into()),
            })
            .await
            .unwrap();

        let calls = tg.calls.lock().unwrap();
        assert!(calls.iter().any(|c| matches!(
            c,
            RecordedTelegramCall::EditInline { text, .. } if text.contains("Buy oat milk")
        )));
        drop(calls);

        // Run `.notes --simple` -> renders plain text without inline query.
        let before_simple = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 42,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 3,
                sender_id: Some(42),
                sender_name: Some("Owner".into()),
                sender_username: None,
                is_outgoing: true,
                text: ".notes --simple".into(),
                reply_to_msg_id: None,
                timestamp: 102,
            })
            .await
            .unwrap();
        let calls = tg.calls.lock().unwrap();
        let recent = &calls[before_simple..];
        assert!(
            !recent
                .iter()
                .any(|c| matches!(c, RecordedTelegramCall::SendInline { .. }))
        );
        assert!(recent.iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text.contains("milk")
        )));
    }

    #[tokio::test]
    async fn loads_and_executes_cross_wasm_shell_pipelines() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("xiks_wasm_pipe_test_{uniq}"));
        let filter_dir = base.join("pipe_filter");
        let data_dir = base.join("data");
        std::fs::create_dir_all(filter_dir.join("src")).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        std::fs::write(
            filter_dir.join("Cargo.toml"),
            "[package]\nname = \"pipe_filter\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n[dependencies]\nxiks-sdk = { git = \"https://github.com/xiks-userbot/xiks-sdk\" }\nxiks-types = { git = \"https://github.com/xiks-userbot/xiks-types\" }\n",
        )
        .unwrap();
        std::fs::write(
            filter_dir.join("src/lib.rs"),
            r#"use xiks_sdk::{Context, SdkResult, XiksPlugin, export_plugin};
use xiks_types::{
    ArgSpec, BuiltinAction, Capability, CapabilitySet, CardField, CardStatus, CardView,
    CommandInvocation, CommandSpec, FlagSpec, ModuleManifest, ModuleSourceKind, RichBuilder,
    UiButton, UiView,
};

#[derive(Default)]
pub struct PipeFilter;

impl XiksPlugin for PipeFilter {
    fn manifest(&self) -> ModuleManifest {
        let mut m = ModuleManifest::new("test.pipe_filter", "PipeFilter", "0.1.0");
        m.source_kind = ModuleSourceKind::Wasm;
        m.capabilities = CapabilitySet::from_caps([
            Capability::InlineUi,
            Capability::TelegramSend,
            Capability::TelegramMutate,
        ]);
        m.commands = vec![
            CommandSpec::new("echo", "Print arguments")
                .with_flags([FlagSpec::switch("newline", Some('n'), "Append newline")])
                .with_args([ArgSpec::optional("text", "Text")]),
            CommandSpec::new("upper", "Uppercase stdin")
                .with_flags([FlagSpec::switch("trim", Some('t'), "Trim whitespace")]),
            CommandSpec::new("tr", "Replace substring")
                .with_args([
                    ArgSpec::required("from", "Find"),
                    ArgSpec::required("to", "Replace"),
                ]),
        ];
        m
    }

    fn on_command(&self, ctx: &Context, inv: CommandInvocation) -> SdkResult<()> {
        match inv.command.as_str() {
            "echo" => {
                let text = inv.args.join(" ").replace("\\n", "\n");
                if inv.piped || inv.simple {
                    ctx.stdout(&text);
                } else {
                    let view = UiView::Card(CardView {
                        title: "Echo".into(),
                        status: CardStatus::Info,
                        description: Some(RichBuilder::new().text(&text).build()),
                        fields: vec![CardField {
                            label: "Bytes".into(),
                            value: text.len().to_string(),
                            code: true,
                        }],
                        collapsible_details: None,
                        rows: vec![vec![UiButton::builtin("Close", BuiltinAction::Close)]],
                    });
                    ctx.emit_view(&inv, &view)?;
                }
            }
            "upper" => {
                let mut input = inv.stdin_text().unwrap_or("").to_string();
                if inv.has_flag("trim") {
                    input = input.trim().to_string();
                }
                ctx.stdout(&input.to_uppercase());
            }
            "tr" => {
                let input = inv.stdin_text().unwrap_or("");
                let from = inv.args.first().map(String::as_str).unwrap_or("");
                let to = inv.args.get(1).map(String::as_str).unwrap_or("");
                ctx.stdout(&input.replace(from, to));
            }
            _ => {}
        }
        Ok(())
    }
}

export_plugin!(PipeFilter);
"#,
        )
        .unwrap();

        let filter_wasm =
            xiks_core::rust_builder::build_wasm_from_dir(&data_dir, &filter_dir, None, None)
                .await
                .expect("failed compiling pipe_filter test plugin");
        let filter_path = base.join("pipe_filter.wasm");
        std::fs::write(&filter_path, &filter_wasm.bytes).unwrap();

        let notes_bytes = ensure_example_notes_wasm(&data_dir).await;
        let notes_path = base.join("example_notes.wasm");
        std::fs::write(&notes_path, &notes_bytes).unwrap();

        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 42,
                prefixes: vec![">".into()],
                inline_bot_username: Some("xiks_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();

        let runtime = Arc::new(WasmRuntime::new().unwrap());
        core.registry
            .register_loader(Arc::new(WasmPluginLoader::new(runtime)));

        let pf_manifest = core
            .registry
            .load_location(filter_path.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(pf_manifest.id, "test.pipe_filter");

        core.registry
            .load_location(notes_path.to_str().unwrap(), None)
            .await
            .unwrap();

        let mk_msg = |id: i32, text: &str| IncomingMessage {
            chat_id: 42,
            chat_kind: ChatKind::Private,
            chat_title: None,
            message_id: id,
            sender_id: Some(42),
            sender_name: Some("Owner".into()),
            sender_username: None,
            is_outgoing: true,
            text: text.into(),
            reply_to_msg_id: None,
            timestamp: 200 + id as i64,
        };

        // 1. `>echo` sends inline UI via companion bot; `>echo --simple` outputs text.
        core.dispatcher
            .dispatch_message(mk_msg(1, ">echo hello"))
            .await
            .unwrap();
        assert!(
            tg.calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, RecordedTelegramCall::SendInline { .. }))
        );

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(mk_msg(2, ">echo --simple plain"))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text == "plain"
        )));

        // 2. Multi-stage WASM pipeline (`echo | tr | upper`).
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(mk_msg(3, ">echo \"alpha beta\" | >tr beta gamma | upper"))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text == "ALPHA GAMMA"
        )));

        // 3. Universal `--help --simple` on WASM plugin command.
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(mk_msg(4, ">upper --help --simple"))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. }
                if text.contains("Использование:") && text.contains("--trim") && text.contains("--simple")
        )));

        // 4. Cross-WASM pipeline: `example.notes` -> `pipe_filter` (`notes | tr | upper`).
        core.dispatcher
            .dispatch_message(mk_msg(5, ">note coffee Oat latte"))
            .await
            .unwrap();
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(mk_msg(6, ">notes | >tr latte espresso | upper"))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. }
                if text.contains("COFFEE") && text.contains("ESPRESSO")
        )));

        let _ = std::fs::remove_dir_all(&base);
    }
}
