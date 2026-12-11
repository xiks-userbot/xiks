use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::OnceLock;
use xiks_types::{
    CallbackEvent, ChatKind, CommandInvocation, ConfigValue, CoreInfo, IncomingMessage,
    InlineQueryEvent, InlineResultItem, ModuleManifest, SendOptions, SentMessage, UiView,
};

#[doc(hidden)]
pub mod wit {
    wit_bindgen::generate!({
        world: "plugin",
        path: "wit",
        pub_export_macro: true,
        export_macro_name: "export_wit",
    });
}

use wit::xiks::plugin::host;
pub use wit::xiks::plugin::types as wit_types;

#[derive(Debug, Clone)]
pub struct SdkError {
    pub code: String,
    pub message: String,
}

impl SdkError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn message(message: impl Into<String>) -> Self {
        Self::new("plugin_error", message)
    }
}

impl std::fmt::Display for SdkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for SdkError {}

impl From<wit_types::PluginError> for SdkError {
    fn from(value: wit_types::PluginError) -> Self {
        Self {
            code: value.code,
            message: value.message,
        }
    }
}

impl From<SdkError> for wit_types::PluginError {
    fn from(value: SdkError) -> Self {
        Self {
            code: value.code,
            message: value.message,
        }
    }
}

impl From<serde_json::Error> for SdkError {
    fn from(value: serde_json::Error) -> Self {
        Self::new("serde", value.to_string())
    }
}

pub type SdkResult<T> = Result<T, SdkError>;

/// Ergonomic host context available inside plugin handlers.
#[derive(Clone, Copy, Default)]
pub struct Context;

impl Context {
    pub fn log_info(&self, msg: &str) {
        host::log(host::LogLevel::Info, msg);
    }

    pub fn log_warn(&self, msg: &str) {
        host::log(host::LogLevel::Warn, msg);
    }

    pub fn log_error(&self, msg: &str) {
        host::log(host::LogLevel::Error, msg);
    }

    pub fn core_info(&self) -> CoreInfo {
        serde_json::from_str(&host::core_info_json()).unwrap_or_default()
    }

    pub fn config(&self, key: &str) -> SdkResult<Option<ConfigValue>> {
        match host::config_get(key)? {
            Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            None => Ok(None),
        }
    }

    pub fn storage_get<T: DeserializeOwned>(&self, key: &str) -> SdkResult<Option<T>> {
        match host::storage_get(key)? {
            Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            None => Ok(None),
        }
    }

    pub fn storage_set<T: Serialize>(&self, key: &str, value: &T) -> SdkResult<()> {
        let json = serde_json::to_string(value)?;
        host::storage_set(key, &json)?;
        Ok(())
    }

    pub fn storage_delete(&self, key: &str) -> SdkResult<bool> {
        Ok(host::storage_delete(key)?)
    }

    pub fn storage_keys(&self, prefix: Option<&str>) -> SdkResult<Vec<String>> {
        Ok(host::storage_keys(prefix)?)
    }

    pub fn send_html(
        &self,
        chat_id: i64,
        html: &str,
        reply_to: Option<i32>,
    ) -> SdkResult<SentMessage> {
        let sent = host::telegram_send(
            chat_id,
            html,
            host::SendOptions {
                reply_to,
                parse_html: true,
                disable_preview: true,
                silent: false,
            },
        )?;
        Ok(SentMessage {
            chat_id: sent.chat_id,
            message_id: sent.message_id,
        })
    }

    pub fn edit_html(&self, chat_id: i64, message_id: i32, html: &str) -> SdkResult<()> {
        host::telegram_edit(
            chat_id,
            message_id,
            html,
            host::SendOptions {
                reply_to: None,
                parse_html: true,
                disable_preview: true,
                silent: false,
            },
        )?;
        Ok(())
    }

    /// Hikka-inspired `utils.answer` equivalent: edits outgoing message, otherwise replies.
    pub fn answer_html(&self, msg: &IncomingMessage, html: &str) -> SdkResult<SentMessage> {
        if msg.is_outgoing {
            self.edit_html(msg.chat_id, msg.message_id, html)?;
            Ok(SentMessage {
                chat_id: msg.chat_id,
                message_id: msg.message_id,
            })
        } else {
            self.send_html(msg.chat_id, html, Some(msg.message_id))
        }
    }

    pub fn delete_messages(
        &self,
        chat_id: i64,
        message_ids: &[i32],
        revoke: bool,
    ) -> SdkResult<()> {
        host::telegram_delete(chat_id, message_ids, revoke)?;
        Ok(())
    }

    pub fn send_view(
        &self,
        chat_id: i64,
        reply_to: Option<i32>,
        view: &UiView,
    ) -> SdkResult<String> {
        let json = serde_json::to_string(view)?;
        Ok(host::ui_send_view(chat_id, reply_to, &json)?)
    }

    pub fn stdout(&self, text: &str) {
        host::io_write(text, false);
    }

    pub fn stdout_html(&self, html: &str) {
        host::io_write(html, true);
    }

    /// Answer a command respecting pipelines (`|`): writes to `stdout` when piped, else edits/replies.
    pub fn answer_command_html(&self, inv: &CommandInvocation, html: &str) -> SdkResult<()> {
        if inv.piped {
            host::io_write(html, true);
            return Ok(());
        }
        self.answer_html(&inv.message, html)?;
        Ok(())
    }

    /// Emit a `UiView` respecting companion availability, `--simple`, and shell pipelines.
    pub fn emit_view(&self, inv: &CommandInvocation, view: &UiView) -> SdkResult<String> {
        let reply_to = if inv.message.is_outgoing {
            None
        } else {
            Some(inv.message.message_id)
        };
        self.send_view(inv.message.chat_id, reply_to, view)
    }

    pub fn edit_view(&self, session_id: &str, view: &UiView) -> SdkResult<()> {
        let json = serde_json::to_string(view)?;
        host::ui_edit_view(session_id, &json)?;
        Ok(())
    }

    pub fn answer_callback(
        &self,
        callback_id: &str,
        text: Option<&str>,
        alert: bool,
    ) -> SdkResult<()> {
        host::ui_answer_callback(callback_id, text, alert)?;
        Ok(())
    }

    pub fn answer_inline(
        &self,
        query_id: i64,
        results: &[InlineResultItem],
        cache_time: u32,
        is_personal: bool,
    ) -> SdkResult<()> {
        let json = serde_json::to_string(results)?;
        host::ui_answer_inline(query_id, &json, cache_time, is_personal)?;
        Ok(())
    }

    pub fn http_get(&self, url: &str) -> SdkResult<host::HttpResponse> {
        let resp = host::http_fetch(&host::HttpRequest {
            method: "GET".into(),
            url: url.into(),
            headers: Vec::new(),
            body: None,
            timeout_ms: Some(15_000),
        })?;
        Ok(resp)
    }
}

/// Trait implemented by Rust WASM plugins using `xiks_sdk`.
pub trait XiksPlugin: Default + Send + Sync + 'static {
    fn manifest(&self) -> ModuleManifest;

    fn on_load(&self, _ctx: &Context) -> SdkResult<()> {
        Ok(())
    }

    fn on_unload(&self, _ctx: &Context) -> SdkResult<()> {
        Ok(())
    }

    fn on_config_changed(&self, _ctx: &Context, _key: &str, _value: ConfigValue) -> SdkResult<()> {
        Ok(())
    }

    fn on_command(&self, _ctx: &Context, _inv: CommandInvocation) -> SdkResult<()> {
        Ok(())
    }

    fn on_watcher(&self, _ctx: &Context, _msg: IncomingMessage) -> SdkResult<()> {
        Ok(())
    }

    fn on_callback(&self, _ctx: &Context, _cb: CallbackEvent) -> SdkResult<()> {
        Ok(())
    }

    fn on_inline_query(&self, _ctx: &Context, _iq: InlineQueryEvent) -> SdkResult<()> {
        Ok(())
    }

    fn on_tick(&self, _ctx: &Context, _loop_name: &str) -> SdkResult<()> {
        Ok(())
    }
}

#[doc(hidden)]
pub struct PluginBridge<T: XiksPlugin>(PhantomData<T>);

impl<T: XiksPlugin> PluginBridge<T> {
    fn instance() -> &'static T {
        static INSTANCE: OnceLock<Box<dyn std::any::Any + Send + Sync>> = OnceLock::new();
        // Store per-type singleton; a plugin crate exports one concrete type.
        let boxed = INSTANCE.get_or_init(|| Box::new(T::default()));
        boxed
            .downcast_ref::<T>()
            .expect("PluginBridge type mismatch")
    }

    pub fn manifest_json() -> String {
        let manifest = Self::instance().manifest();
        serde_json::to_string(&manifest).expect("manifest serialization")
    }

    pub fn on_load() -> Result<(), wit_types::PluginError> {
        Self::instance().on_load(&Context).map_err(Into::into)
    }

    pub fn on_unload() -> Result<(), wit_types::PluginError> {
        Self::instance().on_unload(&Context).map_err(Into::into)
    }

    pub fn on_config_changed(
        key: String,
        value_json: String,
    ) -> Result<(), wit_types::PluginError> {
        let value: ConfigValue = serde_json::from_str(&value_json).map_err(SdkError::from)?;
        Self::instance()
            .on_config_changed(&Context, &key, value)
            .map_err(Into::into)
    }

    pub fn on_command(inv: wit_types::CommandInvocation) -> Result<(), wit_types::PluginError> {
        let flags: BTreeMap<String, Option<String>> =
            serde_json::from_str(&inv.flags_json).map_err(SdkError::from)?;
        let converted = CommandInvocation {
            command: inv.command,
            alias_used: inv.alias_used,
            prefix_used: inv.prefix_used,
            raw_args: inv.raw_args,
            args: inv.args,
            flags,
            stdin: inv.stdin,
            simple: inv.simple,
            piped: inv.piped,
            message: convert_msg(inv.message),
        };
        Self::instance()
            .on_command(&Context, converted)
            .map_err(Into::into)
    }

    pub fn on_watcher(msg: wit_types::IncomingMessage) -> Result<(), wit_types::PluginError> {
        Self::instance()
            .on_watcher(&Context, convert_msg(msg))
            .map_err(Into::into)
    }

    pub fn on_callback(cb: wit_types::CallbackEvent) -> Result<(), wit_types::PluginError> {
        Self::instance()
            .on_callback(
                &Context,
                CallbackEvent {
                    session_id: cb.session_id,
                    callback_id: cb.callback_id,
                    payload: cb.payload,
                    user_id: cb.user_id,
                    chat_id: cb.chat_id,
                    message_id: cb.message_id,
                    is_inline: cb.is_inline,
                    inline_message_id: cb.inline_message_id,
                },
            )
            .map_err(Into::into)
    }

    pub fn on_inline_query(iq: wit_types::InlineQueryEvent) -> Result<(), wit_types::PluginError> {
        Self::instance()
            .on_inline_query(
                &Context,
                InlineQueryEvent {
                    query_id: iq.query_id,
                    user_id: iq.user_id,
                    query: iq.query,
                    offset: iq.offset,
                    chat_type: iq.chat_type,
                },
            )
            .map_err(Into::into)
    }

    pub fn on_tick(loop_name: String) -> Result<(), wit_types::PluginError> {
        Self::instance()
            .on_tick(&Context, &loop_name)
            .map_err(Into::into)
    }
}

fn convert_msg(msg: wit_types::IncomingMessage) -> IncomingMessage {
    IncomingMessage {
        chat_id: msg.chat_id,
        chat_kind: match msg.chat_kind {
            wit_types::ChatKind::PrivateChat => ChatKind::Private,
            wit_types::ChatKind::Group => ChatKind::Group,
            wit_types::ChatKind::Supergroup => ChatKind::Supergroup,
            wit_types::ChatKind::Channel => ChatKind::Channel,
            wit_types::ChatKind::Bot => ChatKind::Bot,
            wit_types::ChatKind::Unknown => ChatKind::Unknown,
        },
        chat_title: msg.chat_title,
        message_id: msg.message_id,
        sender_id: msg.sender_id,
        sender_name: msg.sender_name,
        sender_username: msg.sender_username,
        is_outgoing: msg.is_outgoing,
        text: msg.text,
        reply_to_msg_id: msg.reply_to_msg_id,
        timestamp: msg.timestamp,
    }
}

#[macro_export]
macro_rules! export_plugin {
    ($plugin_ty:ty) => {
        struct _XiksExportedPlugin;

        impl $crate::wit::Guest for _XiksExportedPlugin {
            fn manifest_json() -> String {
                $crate::PluginBridge::<$plugin_ty>::manifest_json()
            }
            fn on_load() -> Result<(), $crate::wit_types::PluginError> {
                $crate::PluginBridge::<$plugin_ty>::on_load()
            }
            fn on_unload() -> Result<(), $crate::wit_types::PluginError> {
                $crate::PluginBridge::<$plugin_ty>::on_unload()
            }
            fn on_config_changed(
                key: String,
                value_json: String,
            ) -> Result<(), $crate::wit_types::PluginError> {
                $crate::PluginBridge::<$plugin_ty>::on_config_changed(key, value_json)
            }
            fn on_command(
                inv: $crate::wit_types::CommandInvocation,
            ) -> Result<(), $crate::wit_types::PluginError> {
                $crate::PluginBridge::<$plugin_ty>::on_command(inv)
            }
            fn on_watcher(
                msg: $crate::wit_types::IncomingMessage,
            ) -> Result<(), $crate::wit_types::PluginError> {
                $crate::PluginBridge::<$plugin_ty>::on_watcher(msg)
            }
            fn on_callback(
                cb: $crate::wit_types::CallbackEvent,
            ) -> Result<(), $crate::wit_types::PluginError> {
                $crate::PluginBridge::<$plugin_ty>::on_callback(cb)
            }
            fn on_inline_query(
                iq: $crate::wit_types::InlineQueryEvent,
            ) -> Result<(), $crate::wit_types::PluginError> {
                $crate::PluginBridge::<$plugin_ty>::on_inline_query(iq)
            }
            fn on_tick(loop_name: String) -> Result<(), $crate::wit_types::PluginError> {
                $crate::PluginBridge::<$plugin_ty>::on_tick(loop_name)
            }
        }

        $crate::wit::export_wit!(_XiksExportedPlugin with_types_in $crate::wit);
    };
}

#[allow(unused_imports)]
use SendOptions as _;
pub use xiks_types as types;
