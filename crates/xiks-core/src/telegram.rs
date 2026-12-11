use crate::error::Result;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use xiks_types::{
    ButtonStyle, DownloadedMedia, IncomingMessage, PeerInfo, RichText, SendOptions, SentMessage,
};

/// Button with opaque <=64-byte callback token ready for Telegram MTProto serialization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompiledButtonAction {
    CallbackData(String),
    Url(String),
    SwitchInline { query: String, current_chat: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledButton {
    pub text: String,
    pub emoji_id: Option<i64>,
    pub style: ButtonStyle,
    pub action: CompiledButtonAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledInlineResult {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub thumb_url: Option<String>,
    pub content: RichText,
    pub rows: Vec<Vec<CompiledButton>>,
}

/// Abstract Telegram gateway implemented by `xiks-tg` (via `grammers-*`) and mocked in tests.
#[async_trait]
pub trait TelegramGateway: Send + Sync {
    async fn send_message(
        &self,
        chat_id: i64,
        content: &RichText,
        opts: SendOptions,
        rows: Option<&[Vec<CompiledButton>]>,
    ) -> Result<SentMessage>;

    async fn edit_message(
        &self,
        chat_id: i64,
        message_id: i32,
        content: &RichText,
        opts: SendOptions,
        rows: Option<&[Vec<CompiledButton>]>,
    ) -> Result<()>;

    async fn delete_messages(&self, chat_id: i64, message_ids: &[i32], revoke: bool) -> Result<()>;

    /// Attempt to send an interactive inline form via companion bot (`@bot <token>`).
    /// Returns `Ok(None)` when inline bots are unavailable or forbidden in the target chat,
    /// allowing `UiEngine` to fall back gracefully to a styled message.
    async fn send_inline_view(
        &self,
        chat_id: i64,
        reply_to: Option<i32>,
        bot_username: &str,
        inline_query_token: &str,
    ) -> Result<Option<SentMessage>>;

    async fn edit_inline_message(
        &self,
        inline_message_id: &str,
        content: &RichText,
        rows: &[Vec<CompiledButton>],
    ) -> Result<()>;

    async fn answer_callback(
        &self,
        callback_id: &str,
        text: Option<&str>,
        alert: bool,
    ) -> Result<()>;

    async fn answer_inline_query(
        &self,
        query_id: i64,
        results: &[CompiledInlineResult],
        cache_time: u32,
        is_personal: bool,
    ) -> Result<()>;

    async fn get_peer_info(&self, peer_id: i64) -> Result<Option<PeerInfo>>;

    async fn get_messages(
        &self,
        _chat_id: i64,
        _message_ids: &[i32],
    ) -> Result<Vec<Option<IncomingMessage>>> {
        Ok(Vec::new())
    }

    async fn get_history(
        &self,
        _chat_id: i64,
        _limit: usize,
        _offset_id: i32,
    ) -> Result<Vec<IncomingMessage>> {
        Ok(Vec::new())
    }

    async fn resolve_username(&self, _username: &str) -> Result<Option<PeerInfo>> {
        Ok(None)
    }

    async fn download_media(
        &self,
        _chat_id: i64,
        _message_id: i32,
    ) -> Result<Option<DownloadedMedia>> {
        Ok(None)
    }

    async fn send_document(
        &self,
        chat_id: i64,
        _file_name: &str,
        _bytes: Vec<u8>,
        caption: &RichText,
        opts: SendOptions,
    ) -> Result<SentMessage> {
        self.send_message(chat_id, caption, opts, None).await
    }
}

/// Recorded outbound action for offline unit & integration tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedTelegramCall {
    Send {
        chat_id: i64,
        text: String,
        has_buttons: bool,
    },
    SendDocument {
        chat_id: i64,
        file_name: String,
        bytes: Vec<u8>,
        caption: String,
    },
    Edit {
        chat_id: i64,
        message_id: i32,
        text: String,
    },
    Delete {
        chat_id: i64,
        message_ids: Vec<i32>,
    },
    SendInline {
        chat_id: i64,
        reply_to: Option<i32>,
        bot_username: String,
        token: String,
    },
    EditInline {
        inline_message_id: String,
        text: String,
        rows: usize,
    },
    AnswerCallback {
        callback_id: String,
        text: Option<String>,
        alert: bool,
    },
}

#[derive(Default, Clone)]
pub struct MemoryTelegramGateway {
    pub calls: Arc<Mutex<Vec<RecordedTelegramCall>>>,
    pub inline_supported: bool,
    next_msg_id: Arc<Mutex<i32>>,
    seeded_messages: Arc<Mutex<HashMap<(i64, i32), IncomingMessage>>>,
    seeded_media: Arc<Mutex<HashMap<(i64, i32), DownloadedMedia>>>,
    seeded_peers_by_name: Arc<Mutex<HashMap<String, PeerInfo>>>,
    seeded_peers_by_id: Arc<Mutex<HashMap<i64, PeerInfo>>>,
}

impl MemoryTelegramGateway {
    pub fn new(inline_supported: bool) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            inline_supported,
            next_msg_id: Arc::new(Mutex::new(100)),
            seeded_messages: Arc::new(Mutex::new(HashMap::new())),
            seeded_media: Arc::new(Mutex::new(HashMap::new())),
            seeded_peers_by_name: Arc::new(Mutex::new(HashMap::new())),
            seeded_peers_by_id: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn seed_message(&self, msg: IncomingMessage) {
        self.seeded_messages
            .lock()
            .expect("seeded messages")
            .insert((msg.chat_id, msg.message_id), msg);
    }

    pub fn seed_media(&self, chat_id: i64, message_id: i32, media: DownloadedMedia) {
        self.seeded_media
            .lock()
            .expect("seeded media")
            .insert((chat_id, message_id), media);
    }

    pub fn seed_peer(&self, peer: PeerInfo) {
        if let Some(username) = &peer.username {
            self.seeded_peers_by_name
                .lock()
                .expect("seeded peers name")
                .insert(
                    username.trim_start_matches('@').to_lowercase(),
                    peer.clone(),
                );
        }
        self.seeded_peers_by_id
            .lock()
            .expect("seeded peers id")
            .insert(peer.id, peer);
    }

    fn alloc_msg_id(&self) -> i32 {
        let mut id = self.next_msg_id.lock().expect("msg_id lock");
        *id += 1;
        *id
    }
}

#[async_trait]
impl TelegramGateway for MemoryTelegramGateway {
    async fn send_message(
        &self,
        chat_id: i64,
        content: &RichText,
        _opts: SendOptions,
        rows: Option<&[Vec<CompiledButton>]>,
    ) -> Result<SentMessage> {
        self.calls
            .lock()
            .expect("calls")
            .push(RecordedTelegramCall::Send {
                chat_id,
                text: content.text.clone(),
                has_buttons: rows.is_some_and(|r| !r.is_empty()),
            });
        Ok(SentMessage {
            chat_id,
            message_id: self.alloc_msg_id(),
        })
    }

    async fn send_document(
        &self,
        chat_id: i64,
        file_name: &str,
        bytes: Vec<u8>,
        caption: &RichText,
        _opts: SendOptions,
    ) -> Result<SentMessage> {
        let message_id = self.alloc_msg_id();
        self.calls
            .lock()
            .expect("calls")
            .push(RecordedTelegramCall::SendDocument {
                chat_id,
                file_name: file_name.to_string(),
                bytes: bytes.clone(),
                caption: caption.text.clone(),
            });
        self.seed_media(
            chat_id,
            message_id,
            DownloadedMedia {
                file_name: Some(file_name.to_string()),
                mime_type: Some("application/gzip".into()),
                bytes,
            },
        );
        Ok(SentMessage {
            chat_id,
            message_id,
        })
    }

    async fn edit_message(
        &self,
        chat_id: i64,
        message_id: i32,
        content: &RichText,
        _opts: SendOptions,
        _rows: Option<&[Vec<CompiledButton>]>,
    ) -> Result<()> {
        self.calls
            .lock()
            .expect("calls")
            .push(RecordedTelegramCall::Edit {
                chat_id,
                message_id,
                text: content.text.clone(),
            });
        Ok(())
    }

    async fn delete_messages(
        &self,
        chat_id: i64,
        message_ids: &[i32],
        _revoke: bool,
    ) -> Result<()> {
        self.calls
            .lock()
            .expect("calls")
            .push(RecordedTelegramCall::Delete {
                chat_id,
                message_ids: message_ids.to_vec(),
            });
        Ok(())
    }

    async fn send_inline_view(
        &self,
        chat_id: i64,
        reply_to: Option<i32>,
        bot_username: &str,
        inline_query_token: &str,
    ) -> Result<Option<SentMessage>> {
        if !self.inline_supported {
            return Ok(None);
        }
        self.calls
            .lock()
            .expect("calls")
            .push(RecordedTelegramCall::SendInline {
                chat_id,
                reply_to,
                bot_username: bot_username.to_string(),
                token: inline_query_token.to_string(),
            });
        Ok(Some(SentMessage {
            chat_id,
            message_id: self.alloc_msg_id(),
        }))
    }

    async fn edit_inline_message(
        &self,
        inline_message_id: &str,
        content: &RichText,
        rows: &[Vec<CompiledButton>],
    ) -> Result<()> {
        self.calls
            .lock()
            .expect("calls")
            .push(RecordedTelegramCall::EditInline {
                inline_message_id: inline_message_id.to_string(),
                text: content.text.clone(),
                rows: rows.len(),
            });
        Ok(())
    }

    async fn answer_callback(
        &self,
        callback_id: &str,
        text: Option<&str>,
        alert: bool,
    ) -> Result<()> {
        self.calls
            .lock()
            .expect("calls")
            .push(RecordedTelegramCall::AnswerCallback {
                callback_id: callback_id.to_string(),
                text: text.map(str::to_string),
                alert,
            });
        Ok(())
    }

    async fn answer_inline_query(
        &self,
        _query_id: i64,
        _results: &[CompiledInlineResult],
        _cache_time: u32,
        _is_personal: bool,
    ) -> Result<()> {
        Ok(())
    }

    async fn get_peer_info(&self, peer_id: i64) -> Result<Option<PeerInfo>> {
        Ok(self
            .seeded_peers_by_id
            .lock()
            .expect("seeded peers id")
            .get(&peer_id)
            .cloned())
    }

    async fn get_messages(
        &self,
        chat_id: i64,
        message_ids: &[i32],
    ) -> Result<Vec<Option<IncomingMessage>>> {
        let guard = self.seeded_messages.lock().expect("seeded messages");
        Ok(message_ids
            .iter()
            .map(|id| guard.get(&(chat_id, *id)).cloned())
            .collect())
    }

    async fn get_history(
        &self,
        chat_id: i64,
        limit: usize,
        offset_id: i32,
    ) -> Result<Vec<IncomingMessage>> {
        let guard = self.seeded_messages.lock().expect("seeded messages");
        let mut msgs: Vec<IncomingMessage> = guard
            .values()
            .filter(|m| m.chat_id == chat_id && (offset_id == 0 || m.message_id < offset_id))
            .cloned()
            .collect();
        msgs.sort_by(|a, b| b.message_id.cmp(&a.message_id));
        msgs.truncate(limit);
        Ok(msgs)
    }

    async fn resolve_username(&self, username: &str) -> Result<Option<PeerInfo>> {
        let clean = username.trim().trim_start_matches('@').to_lowercase();
        Ok(self
            .seeded_peers_by_name
            .lock()
            .expect("seeded peers name")
            .get(&clean)
            .cloned())
    }

    async fn download_media(
        &self,
        chat_id: i64,
        message_id: i32,
    ) -> Result<Option<DownloadedMedia>> {
        Ok(self
            .seeded_media
            .lock()
            .expect("seeded media")
            .get(&(chat_id, message_id))
            .cloned())
    }
}
