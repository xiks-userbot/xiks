use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ChatKind {
    Private,
    Group,
    Supergroup,
    Channel,
    Bot,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncomingMessage {
    pub chat_id: i64,
    pub chat_kind: ChatKind,
    pub chat_title: Option<String>,
    pub message_id: i32,
    pub sender_id: Option<i64>,
    pub sender_name: Option<String>,
    pub sender_username: Option<String>,
    pub is_outgoing: bool,
    pub text: String,
    pub reply_to_msg_id: Option<i32>,
    pub timestamp: i64,
}

impl IncomingMessage {
    /// Normalize `sender_id` and `is_outgoing` using `owner_id`:
    /// promotes Saved Messages (`Private` self-chat) and sync updates where MTProto reports
    /// `out = false` even though `sender_id == Some(owner_id)`, and populates `sender_id`
    /// when outgoing DMs omit it.
    pub fn normalize_owner(&mut self, owner_id: i64) {
        if owner_id == 0 {
            return;
        }
        let is_saved_messages = self.chat_kind == ChatKind::Private && self.chat_id == owner_id;
        if !self.is_outgoing && (self.sender_id == Some(owner_id) || is_saved_messages) {
            self.is_outgoing = true;
        }
        if self.is_outgoing && self.sender_id.is_none() {
            self.sender_id = Some(owner_id);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInvocation {
    pub command: String,
    pub alias_used: String,
    pub prefix_used: String,
    pub raw_args: String,
    pub args: Vec<String>,
    #[serde(default)]
    pub flags: BTreeMap<String, Option<String>>,
    #[serde(default)]
    pub stdin: Option<String>,
    #[serde(default)]
    pub simple: bool,
    #[serde(default)]
    pub piped: bool,
    pub message: IncomingMessage,
}

impl CommandInvocation {
    pub fn has_flag(&self, name: &str) -> bool {
        self.flags.contains_key(name)
    }

    pub fn flag_value(&self, name: &str) -> Option<&str> {
        self.flags.get(name).and_then(|v| v.as_deref())
    }

    pub fn is_help_requested(&self) -> bool {
        self.has_flag("help") || self.has_flag("h")
    }

    pub fn is_simple_requested(&self) -> bool {
        self.simple || self.has_flag("simple") || self.has_flag("s")
    }

    pub fn stdin_text(&self) -> Option<&str> {
        self.stdin.as_deref()
    }

    /// Returns `stdin` if piped from a previous command, otherwise `raw_args`.
    pub fn input_or_raw_args(&self) -> &str {
        self.stdin
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.raw_args)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallbackEvent {
    pub session_id: String,
    pub callback_id: String,
    pub payload: String,
    pub user_id: i64,
    pub chat_id: Option<i64>,
    pub message_id: Option<i32>,
    pub is_inline: bool,
    pub inline_message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineQueryEvent {
    pub query_id: i64,
    pub user_id: i64,
    pub query: String,
    pub offset: String,
    pub chat_type: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SendOptions {
    #[serde(default)]
    pub reply_to: Option<i32>,
    #[serde(default)]
    pub parse_html: bool,
    #[serde(default)]
    pub disable_preview: bool,
    #[serde(default)]
    pub silent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentMessage {
    pub chat_id: i64,
    pub message_id: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub id: i64,
    pub kind: ChatKind,
    pub title: String,
    pub username: Option<String>,
}

/// Binary media payload downloaded from a Telegram message attachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadedMedia {
    pub file_name: Option<String>,
    pub mime_type: Option<String>,
    pub bytes: Vec<u8>,
}
