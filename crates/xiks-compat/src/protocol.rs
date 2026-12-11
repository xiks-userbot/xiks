use crate::hikka::{HikkaButtonDto, HikkaModuleDto};
use serde::{Deserialize, Serialize};
use xiks_types::{
    CallbackEvent, CommandInvocation, ConfigValue, IncomingMessage, InlineQueryEvent,
    InlineResultItem, ModuleManifest, SendOptions, UiView,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CompatDialect {
    #[default]
    Auto,
    Hikka,
    FriendlyTelegram,
    GeekTg,
    Heroku,
    DragonPyrogram,
    TelethonGeneric,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HostCallKind {
    Log {
        level: String,
        message: String,
    },
    IoWrite {
        text: String,
        #[serde(default)]
        parse_html: bool,
    },
    StorageGet {
        key: String,
    },
    StorageSet {
        key: String,
        value_json: String,
    },
    StorageDelete {
        key: String,
    },
    StorageKeys {
        #[serde(default)]
        prefix: Option<String>,
    },
    ConfigGet {
        key: String,
    },
    CoreInfo,
    TelegramSend {
        chat_id: i64,
        html: String,
        #[serde(default)]
        opts: SendOptions,
    },
    TelegramEdit {
        chat_id: i64,
        message_id: i32,
        html: String,
        #[serde(default)]
        opts: SendOptions,
    },
    TelegramDelete {
        chat_id: i64,
        message_ids: Vec<i32>,
        #[serde(default)]
        revoke: bool,
    },
    TelegramAnswer {
        message: IncomingMessage,
        html: String,
        #[serde(default)]
        opts: SendOptions,
    },
    TelegramGetMessages {
        chat_id: i64,
        message_ids: Vec<i32>,
    },
    TelegramGetHistory {
        chat_id: i64,
        #[serde(default = "default_history_limit")]
        limit: usize,
        #[serde(default)]
        offset_id: i32,
    },
    TelegramPeerInfo {
        peer_id: i64,
    },
    TelegramResolveUsername {
        username: String,
    },
    UiSendView {
        chat_id: i64,
        #[serde(default)]
        reply_to: Option<i32>,
        #[serde(default)]
        edit_outgoing_msg_id: Option<i32>,
        view: UiView,
    },
    UiEditView {
        session_id: String,
        view: UiView,
    },
    UiAnswerCallback {
        callback_id: String,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        alert: bool,
    },
    UiAnswerInline {
        query_id: i64,
        results: Vec<InlineResultItem>,
        #[serde(default)]
        cache_time: u32,
        #[serde(default)]
        is_personal: bool,
    },
    HikkaSendForm {
        title: String,
        html_text: String,
        #[serde(default)]
        markup: Vec<Vec<HikkaButtonDto>>,
        chat_id: i64,
        #[serde(default)]
        reply_to: Option<i32>,
        #[serde(default)]
        edit_outgoing_msg_id: Option<i32>,
    },
    HikkaEditForm {
        session_id: String,
        title: String,
        html_text: String,
        #[serde(default)]
        markup: Vec<Vec<HikkaButtonDto>>,
    },
}

fn default_history_limit() -> usize {
    20
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostToWorker {
    LoadModule {
        path: String,
        dialect: CompatDialect,
    },
    OnLoad {
        module_id: String,
    },
    OnUnload {
        module_id: String,
    },
    OnConfigChanged {
        module_id: String,
        key: String,
        value: ConfigValue,
    },
    OnCommand {
        module_id: String,
        invocation: CommandInvocation,
    },
    OnWatcher {
        module_id: String,
        message: IncomingMessage,
    },
    OnCallback {
        module_id: String,
        event: CallbackEvent,
    },
    OnInlineQuery {
        module_id: String,
        event: InlineQueryEvent,
    },
    OnTick {
        module_id: String,
        loop_name: String,
    },
    HostReply {
        call_id: u64,
        ok: bool,
        payload: serde_json::Value,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerToHost {
    ModuleLoaded {
        manifest: ModuleManifest,
        #[serde(default)]
        requires: Vec<String>,
    },
    HikkaModuleLoaded {
        dialect: CompatDialect,
        dto: HikkaModuleDto,
        #[serde(default)]
        requires: Vec<String>,
    },
    HostCall {
        call_id: u64,
        module_id: String,
        call: HostCallKind,
    },
    EventAck {
        module_id: String,
        ok: bool,
        error: Option<String>,
    },
}
