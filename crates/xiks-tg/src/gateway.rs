use crate::convert::{
    extract_sent_msg_id, peer_to_info, to_inline_article, to_input_message, to_reply_markup,
    to_tl_entities, to_xiks_message,
};
use crate::session::RusqliteSession;
use async_trait::async_trait;
use grammers_client::Client;
use grammers_client::media::Media;
use grammers_client::update::{CallbackQuery, InlineQuery, Message as UpdateMessage};
use grammers_session::Session;
use grammers_session::types::{PeerId, PeerKind, PeerRef};
use grammers_tl_types as tl;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex;
use xiks_core::{CompiledButton, CompiledInlineResult, CoreError, Result, TelegramGateway};
use xiks_types::{DownloadedMedia, IncomingMessage, PeerInfo, RichText, SendOptions, SentMessage};

const MAX_PENDING_HANDLES: usize = 512;

#[derive(Default)]
struct CallbackHandles {
    callbacks: HashMap<String, CallbackQuery>,
    callback_order: VecDeque<String>,
    inline_queries: HashMap<i64, InlineQuery>,
    inline_query_order: VecDeque<i64>,
    inline_msg_ids: HashMap<String, tl::enums::InputBotInlineMessageId>,
    inline_msg_order: VecDeque<String>,
}

/// Live `TelegramGateway` bridging `xiks-core` to dual User + Companion Bot `grammers` clients.
pub struct GrammersGateway {
    user_client: Client,
    user_session: Arc<RusqliteSession>,
    bot_client: Option<Client>,
    owner_id: i64,
    handles: RwLock<CallbackHandles>,
    peer_refs: RwLock<HashMap<i64, PeerRef>>,
    bot_peer_cache: Mutex<Option<(String, PeerRef)>>,
    seq: AtomicU64,
}

impl GrammersGateway {
    pub fn new(
        user_client: Client,
        user_session: Arc<RusqliteSession>,
        bot_client: Option<Client>,
        owner_id: i64,
    ) -> Self {
        Self {
            user_client,
            user_session,
            bot_client,
            owner_id,
            handles: RwLock::new(CallbackHandles::default()),
            peer_refs: RwLock::new(HashMap::new()),
            bot_peer_cache: Mutex::new(None),
            seq: AtomicU64::new(1),
        }
    }

    pub fn owner_id(&self) -> i64 {
        self.owner_id
    }

    pub fn cache_peer_ref(&self, chat_id: i64, pref: PeerRef) {
        self.peer_refs
            .write()
            .expect("peer_refs lock")
            .insert(chat_id, pref);
    }

    pub async fn remember_message_peers(&self, msg: &UpdateMessage) {
        if let Some(chat_id) = msg.peer_id().bot_api_dialog_id() {
            let pref_opt = if let Some(peer) = msg.peer() {
                peer.to_ref().await.ok().flatten()
            } else {
                msg.peer_ref().await.ok().flatten()
            };
            if let Some(pref) = pref_opt
                && (msg.peer_id().kind() == PeerKind::Chat || pref.auth.hash() != 0)
            {
                self.cache_peer_ref(chat_id, pref);
            }
        }
        if let Some(sender_id) = msg.sender_id()
            && let Some(sid) = sender_id.bot_api_dialog_id()
            && let Ok(Some(spref)) = msg.sender_ref().await
            && (sender_id.kind() == PeerKind::Chat || spref.auth.hash() != 0)
        {
            self.cache_peer_ref(sid, spref);
        }
    }

    pub fn track_callback(&self, cb: CallbackQuery) -> String {
        let query_id = match &cb.raw {
            tl::enums::Update::BotCallbackQuery(u) => u.query_id,
            tl::enums::Update::InlineBotCallbackQuery(u) => u.query_id,
            _ => self.seq.fetch_add(1, Ordering::Relaxed) as i64,
        };
        let key = query_id.to_string();
        let mut guard = self.handles.write().expect("handles lock");
        guard.callbacks.insert(key.clone(), cb);
        guard.callback_order.push_back(key.clone());
        while guard.callback_order.len() > MAX_PENDING_HANDLES {
            if let Some(old) = guard.callback_order.pop_front() {
                guard.callbacks.remove(&old);
            }
        }
        key
    }

    pub fn track_inline_message_id(&self, id: tl::enums::InputBotInlineMessageId) -> String {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let key = format!("im:{seq:x}");
        let mut guard = self.handles.write().expect("handles lock");
        guard.inline_msg_ids.insert(key.clone(), id);
        guard.inline_msg_order.push_back(key.clone());
        while guard.inline_msg_order.len() > MAX_PENDING_HANDLES {
            if let Some(old) = guard.inline_msg_order.pop_front() {
                guard.inline_msg_ids.remove(&old);
            }
        }
        key
    }

    pub fn track_inline_query(&self, iq: InlineQuery) -> i64 {
        let query_id = iq.query_id();
        let mut guard = self.handles.write().expect("handles lock");
        guard.inline_queries.insert(query_id, iq);
        guard.inline_query_order.push_back(query_id);
        while guard.inline_query_order.len() > MAX_PENDING_HANDLES {
            if let Some(old) = guard.inline_query_order.pop_front() {
                guard.inline_queries.remove(&old);
            }
        }
        query_id
    }

    async fn resolve_peer_ref(&self, chat_id: i64) -> Result<PeerRef> {
        let peer_id = PeerId::from_bot_api_dialog_id(chat_id)
            .ok_or_else(|| CoreError::Telegram(format!("invalid Telegram dialog id: {chat_id}")))?;
        if let Some(pref) = self
            .peer_refs
            .read()
            .expect("peer_refs lock")
            .get(&chat_id)
            .copied()
        {
            return Ok(pref);
        }
        if let Ok(Some(pref)) = self.user_session.peer_ref(peer_id).await
            && (peer_id.kind() == PeerKind::Chat || pref.auth.hash() != 0)
        {
            self.cache_peer_ref(chat_id, pref);
            return Ok(pref);
        }
        // Fallback: fetch recent dialogs so new PM/group peers missing from initial warm cache get real access_hash.
        if peer_id.kind() != PeerKind::Chat {
            let mut dialogs = self.user_client.iter_dialogs();
            let mut scanned = 0usize;
            while scanned < 200 {
                match dialogs.next().await {
                    Ok(Some(dialog)) => {
                        scanned += 1;
                        let pref = dialog.peer_ref();
                        if let Some(did) = pref.id.bot_api_dialog_id() {
                            self.cache_peer_ref(did, pref);
                            if did == chat_id {
                                return Ok(pref);
                            }
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        }
        Ok(peer_id.to_ambient_ref())
    }

    async fn resolve_bot_peer(&self, username: &str) -> Result<PeerRef> {
        let normalized = username.trim_start_matches('@').to_string();
        {
            let guard = self.bot_peer_cache.lock().await;
            if let Some((cached_name, cached_ref)) = &*guard
                && cached_name.eq_ignore_ascii_case(&normalized)
            {
                return Ok(*cached_ref);
            }
        }
        let peer = self
            .user_client
            .resolve_username(&normalized)
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?
            .ok_or_else(|| {
                CoreError::Telegram(format!("companion bot @{normalized} was not found"))
            })?;
        let pref = peer
            .to_ref()
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?
            .unwrap_or_else(|| peer.id().to_ambient_ref());
        *self.bot_peer_cache.lock().await = Some((normalized, pref));
        Ok(pref)
    }
}

#[async_trait]
impl TelegramGateway for GrammersGateway {
    async fn send_message(
        &self,
        chat_id: i64,
        content: &RichText,
        opts: SendOptions,
        rows: Option<&[Vec<CompiledButton>]>,
    ) -> Result<SentMessage> {
        let peer = self.resolve_peer_ref(chat_id).await?;
        let input = to_input_message(content, opts, rows);
        let msg = self
            .user_client
            .send_message(peer, input)
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?;
        Ok(SentMessage {
            chat_id,
            message_id: msg.id(),
        })
    }

    async fn edit_message(
        &self,
        chat_id: i64,
        message_id: i32,
        content: &RichText,
        opts: SendOptions,
        _rows: Option<&[Vec<CompiledButton>]>,
    ) -> Result<()> {
        let peer = self.resolve_peer_ref(chat_id).await?;
        // MTProto user accounts cannot attach `ReplyInlineMarkup` in `messages.editMessage`.
        let input = to_input_message(content, opts, None);
        self.user_client
            .edit_message(peer, message_id, input)
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?;
        Ok(())
    }

    async fn delete_messages(
        &self,
        chat_id: i64,
        message_ids: &[i32],
        _revoke: bool,
    ) -> Result<()> {
        if message_ids.is_empty() {
            return Ok(());
        }
        let peer = self.resolve_peer_ref(chat_id).await?;
        self.user_client
            .delete_messages(peer, message_ids)
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?;
        Ok(())
    }

    async fn send_inline_view(
        &self,
        chat_id: i64,
        reply_to: Option<i32>,
        bot_username: &str,
        inline_query_token: &str,
    ) -> Result<Option<SentMessage>> {
        if self.bot_client.is_none() {
            return Ok(None);
        }
        let target_peer = self.resolve_peer_ref(chat_id).await?;
        let bot_peer = match self.resolve_bot_peer(bot_username).await {
            Ok(p) => p,
            Err(err) => {
                tracing::debug!(error = %err, "cannot resolve companion bot, falling back to plain rich text");
                return Ok(None);
            }
        };

        let bot_res = match self
            .user_client
            .invoke(&tl::functions::messages::GetInlineBotResults {
                bot: bot_peer.into(),
                peer: target_peer.into(),
                geo_point: None,
                query: inline_query_token.to_string(),
                offset: String::new(),
            })
            .await
        {
            Ok(tl::enums::messages::BotResults::Results(res)) => res,
            Err(err) => {
                tracing::debug!(error = %err, "GetInlineBotResults failed, using fallback message");
                return Ok(None);
            }
        };

        let Some(first) = bot_res.results.first() else {
            return Ok(None);
        };
        let result_id = match first {
            tl::enums::BotInlineResult::Result(r) => r.id.clone(),
            tl::enums::BotInlineResult::BotInlineMediaResult(r) => r.id.clone(),
        };

        let random_id = rand_id();
        let reply_to_tl = reply_to.map(|id| {
            tl::enums::InputReplyTo::Message(tl::types::InputReplyToMessage {
                reply_to_msg_id: id,
                top_msg_id: None,
                reply_to_peer_id: None,
                quote_text: None,
                quote_entities: None,
                quote_offset: None,
                monoforum_peer_id: None,
                todo_item_id: None,
                poll_option: None,
                quote_rich: None,
            })
        });

        match self
            .user_client
            .invoke(&tl::functions::messages::SendInlineBotResult {
                silent: false,
                background: false,
                clear_draft: false,
                hide_via: false,
                peer: target_peer.into(),
                reply_to: reply_to_tl,
                random_id,
                query_id: bot_res.query_id,
                id: result_id,
                schedule_date: None,
                send_as: None,
                quick_reply_shortcut: None,
                allow_paid_stars: None,
            })
            .await
        {
            Ok(updates) => {
                let message_id = extract_sent_msg_id(&updates).unwrap_or(0);
                Ok(Some(SentMessage {
                    chat_id,
                    message_id,
                }))
            }
            Err(err) => {
                tracing::warn!(error = %err, chat_id, "SendInlineBotResult rejected, using fallback message");
                Ok(None)
            }
        }
    }

    async fn edit_inline_message(
        &self,
        inline_message_id: &str,
        content: &RichText,
        rows: &[Vec<CompiledButton>],
    ) -> Result<()> {
        let Some(bot) = &self.bot_client else {
            return Err(CoreError::Telegram("companion bot is not connected".into()));
        };
        let raw_id = self
            .handles
            .read()
            .expect("handles lock")
            .inline_msg_ids
            .get(inline_message_id)
            .cloned()
            .ok_or_else(|| CoreError::Ui("inline message handle expired".into()))?;

        let dc_id = raw_id.dc_id();
        let safe = content.trimmed();
        let reply_markup = to_reply_markup(rows).map(|m| m.raw);
        let entities = Some(to_tl_entities(&safe.entities)).filter(|e| !e.is_empty());

        bot.invoke_in_dc(
            dc_id,
            &tl::functions::messages::EditInlineBotMessage {
                no_webpage: true,
                invert_media: false,
                id: raw_id,
                message: Some(safe.text).filter(|s| !s.is_empty()),
                media: None,
                reply_markup,
                entities,
                rich_message: None,
            },
        )
        .await
        .map_err(|e| CoreError::Telegram(e.to_string()))?;
        Ok(())
    }

    async fn answer_callback(
        &self,
        callback_id: &str,
        text: Option<&str>,
        alert: bool,
    ) -> Result<()> {
        if callback_id.is_empty() {
            return Ok(());
        }
        let cb = self
            .handles
            .read()
            .expect("handles lock")
            .callbacks
            .get(callback_id)
            .cloned();
        let Some(cb) = cb else {
            return Ok(());
        };
        let mut ans = cb.answer();
        if let Some(msg) = text {
            ans = if alert { ans.alert(msg) } else { ans.text(msg) };
        }
        ans.send()
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))
    }

    async fn answer_inline_query(
        &self,
        query_id: i64,
        results: &[CompiledInlineResult],
        cache_time: u32,
        is_personal: bool,
    ) -> Result<()> {
        let iq = self
            .handles
            .write()
            .expect("handles lock")
            .inline_queries
            .remove(&query_id)
            .ok_or_else(|| CoreError::Telegram(format!("inline query {query_id} not found")))?;

        let articles: Vec<_> = results.iter().map(to_inline_article).collect();
        let mut ans = iq.answer(articles).cache_time(cache_time as i32);
        if is_personal {
            ans = ans.private();
        }
        ans.send()
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))
    }

    async fn get_peer_info(&self, peer_id: i64) -> Result<Option<PeerInfo>> {
        let pref = self.resolve_peer_ref(peer_id).await?;
        let peer = self
            .user_client
            .resolve_peer(pref)
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?;
        Ok(Some(peer_to_info(&peer)))
    }

    async fn get_messages(
        &self,
        chat_id: i64,
        message_ids: &[i32],
    ) -> Result<Vec<Option<IncomingMessage>>> {
        if message_ids.is_empty() {
            return Ok(Vec::new());
        }
        let pref = self.resolve_peer_ref(chat_id).await?;
        let raw = self
            .user_client
            .get_messages_by_id(pref, message_ids)
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?;
        Ok(raw
            .into_iter()
            .map(|opt| opt.as_ref().map(|m| to_xiks_message(m, self.owner_id)))
            .collect())
    }

    async fn get_history(
        &self,
        chat_id: i64,
        limit: usize,
        offset_id: i32,
    ) -> Result<Vec<IncomingMessage>> {
        let pref = self.resolve_peer_ref(chat_id).await?;
        let capped = limit.clamp(1, 200);
        let mut iter = self.user_client.iter_messages(pref).limit(capped);
        if offset_id > 0 {
            iter = iter.offset_id(offset_id);
        }
        let mut out = Vec::with_capacity(capped);
        while let Some(msg) = iter
            .next()
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?
        {
            out.push(to_xiks_message(&msg, self.owner_id));
        }
        Ok(out)
    }

    async fn resolve_username(&self, username: &str) -> Result<Option<PeerInfo>> {
        let clean = username.trim().trim_start_matches('@');
        if clean.is_empty() {
            return Ok(None);
        }
        let peer = self
            .user_client
            .resolve_username(clean)
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?;
        Ok(peer.as_ref().map(peer_to_info))
    }

    async fn download_media(
        &self,
        chat_id: i64,
        message_id: i32,
    ) -> Result<Option<DownloadedMedia>> {
        let pref = self.resolve_peer_ref(chat_id).await?;
        let mut raw = self
            .user_client
            .get_messages_by_id(pref, &[message_id])
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?;
        let Some(Some(msg)) = raw.pop() else {
            return Ok(None);
        };
        let Some(media) = msg.media() else {
            return Ok(None);
        };
        let (file_name, mime_type, expected_size) = match &media {
            Media::Document(doc) => {
                let name = if doc.raw.document.is_some() {
                    doc.name().map(str::to_string)
                } else {
                    None
                };
                (name, doc.mime_type().map(str::to_string), doc.size())
            }
            _ => (None, None, None),
        };
        let max_bytes = xiks_core::module_source::MAX_MODULE_DOWNLOAD_BYTES;
        if let Some(sz) = expected_size
            && sz > max_bytes
        {
            return Err(CoreError::Telegram(format!(
                "вложение слишком большое ({sz} байт, лимит {max_bytes})"
            )));
        }

        let mut download = self.user_client.iter_download(&media);
        let mut bytes = Vec::with_capacity(expected_size.unwrap_or(0).min(1024 * 1024));
        while let Some(chunk) = download
            .next()
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?
        {
            if bytes.len() + chunk.len() > max_bytes {
                return Err(CoreError::Telegram(format!(
                    "превышен лимит скачивания вложения ({max_bytes} байт)"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Some(DownloadedMedia {
            file_name,
            mime_type,
            bytes,
        }))
    }

    async fn send_document(
        &self,
        chat_id: i64,
        file_name: &str,
        bytes: Vec<u8>,
        caption: &RichText,
        opts: SendOptions,
    ) -> Result<SentMessage> {
        let peer = self.resolve_peer_ref(chat_id).await?;
        let total = bytes.len();
        let mut cursor = std::io::Cursor::new(bytes);
        let uploaded = self
            .user_client
            .upload_stream(&mut cursor, total, file_name.to_string())
            .await
            .map_err(|e| CoreError::Telegram(format!("upload_stream failed: {e}")))?;
        let input = to_input_message(caption, opts, None).file(uploaded);
        let sent = self
            .user_client
            .send_message(peer, input)
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?;
        Ok(SentMessage {
            chat_id,
            message_id: sent.id(),
        })
    }
}

fn rand_id() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    (nanos as i64) ^ 0x5a5a_5a5a_1234_5678
}
