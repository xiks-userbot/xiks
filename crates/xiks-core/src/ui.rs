use crate::config::ConfigManager;
use crate::error::{CoreError, Result};
use crate::security::SecurityManager;
use crate::telegram::{
    CompiledButton, CompiledButtonAction, CompiledInlineResult, TelegramGateway,
};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use xiks_types::{
    BuiltinAction, ButtonStyle, CardStatus, CardView, FormView, FrameStyle, GalleryView,
    InlineResultItem, PagedListView, RichBuilder, RichText, SendOptions, SentMessage, ThemeSpec,
    UiButton, UiButtonAction, UiOutputMode, UiView,
};

const MAX_SESSIONS: usize = 1024;
const PROMPT_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub enum PendingPromptKind {
    ConfigValue {
        config_key: String,
    },
    ModuleInput {
        callback_id: String,
        delete_reply: bool,
    },
}

#[derive(Debug, Clone)]
pub struct PendingPrompt {
    pub user_id: i64,
    pub chat_id: i64,
    pub module_id: String,
    pub kind: PendingPromptKind,
    pub ui_session_id: String,
    pub prompt_message_id: Option<i32>,
    pub created_at: Instant,
}

#[derive(Debug, Clone)]
pub struct UiSession {
    pub id: String,
    pub module_id: String,
    pub owner_user_id: i64,
    pub chat_id: i64,
    pub message_id: Option<i32>,
    pub inline_message_id: Option<String>,
    pub view: UiView,
    pub rendered_text: RichText,
    pub buttons: Vec<Vec<UiButton>>,
    pub created_at: Instant,
}

#[derive(Debug, Clone)]
pub enum TokenTarget {
    Button {
        session_id: String,
        action: UiButtonAction,
    },
}

#[derive(Default)]
struct UiState {
    sessions: HashMap<String, UiSession>,
    session_order: VecDeque<String>,
    active_inline_by_chat: HashMap<i64, String>,
    tokens: HashMap<String, TokenTarget>,
    prompts: HashMap<(i64, i64), PendingPrompt>,
}

/// Renders declarative `UiView`s using the active `ThemeSpec` and tracks stateful inline menus.
#[derive(Clone)]
pub struct UiEngine {
    config: ConfigManager,
    security: SecurityManager,
    telegram: Arc<dyn TelegramGateway>,
    state: Arc<RwLock<UiState>>,
    next_id: Arc<AtomicU64>,
}

impl UiEngine {
    pub fn new(
        config: ConfigManager,
        security: SecurityManager,
        telegram: Arc<dyn TelegramGateway>,
    ) -> Self {
        Self {
            config,
            security,
            telegram,
            state: Arc::new(RwLock::new(UiState::default())),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub(crate) fn telegram_arc(&self) -> &dyn TelegramGateway {
        &*self.telegram
    }

    pub fn active_theme(&self) -> ThemeSpec {
        let id = self.config.core_info().theme_id;
        ThemeSpec::by_id(&id).unwrap_or_default()
    }

    pub fn has_companion_bot(&self) -> bool {
        self.config
            .core_info()
            .inline_bot_username
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }

    pub fn render_view(&self, view: &UiView) -> (RichText, Vec<Vec<UiButton>>) {
        let theme = self.active_theme();
        let lang = self.config.core_info().language;
        render_with_theme(&theme, &lang, view)
    }

    /// Render a view as plain/styled text without inline pagination truncation or buttons.
    /// Used when `--simple` is passed, when no companion bot is connected, or for pipe `stdout`.
    pub fn render_text_view(&self, view: &UiView) -> RichText {
        let theme = self.active_theme();
        let lang = self.config.core_info().language;
        render_text_with_theme(&theme, &lang, view)
    }

    /// Create and send a `UiView` (using inline bot form if available, or rich fallback message).
    pub async fn send_view(
        &self,
        module_id: &str,
        owner_user_id: i64,
        chat_id: i64,
        reply_to: Option<i32>,
        edit_outgoing_msg_id: Option<i32>,
        view: UiView,
    ) -> Result<String> {
        self.send_view_with_mode(
            module_id,
            owner_user_id,
            chat_id,
            reply_to,
            edit_outgoing_msg_id,
            view,
            UiOutputMode::Auto,
        )
        .await
    }

    /// Create and send a `UiView` according to the resolved `UiOutputMode`:
    /// - Companion available & `Auto` -> interactive inline UI (falls back to text if inline fails)
    /// - Companion unavailable OR `SimpleText` -> clean non-paginated text output
    #[allow(clippy::too_many_arguments)]
    pub async fn send_view_with_mode(
        &self,
        module_id: &str,
        owner_user_id: i64,
        chat_id: i64,
        reply_to: Option<i32>,
        edit_outgoing_msg_id: Option<i32>,
        view: UiView,
        mode: UiOutputMode,
    ) -> Result<String> {
        let session_id = self.alloc_token("s");
        let bot_username = self.config.core_info().inline_bot_username;

        if mode == UiOutputMode::Auto
            && let Some(bot) = bot_username.as_deref().filter(|s| !s.trim().is_empty())
        {
            let (rendered_text, buttons) = self.render_view(&view);
            if !buttons.is_empty() {
                let session = UiSession {
                    id: session_id.clone(),
                    module_id: module_id.to_string(),
                    owner_user_id,
                    chat_id,
                    message_id: None,
                    inline_message_id: None,
                    view: view.clone(),
                    rendered_text: rendered_text.clone(),
                    buttons,
                    created_at: Instant::now(),
                };
                self.insert_session(session);

                let token = format!("xiks_ui:{session_id}");
                if let Ok(Some(sent)) = self
                    .telegram
                    .send_inline_view(chat_id, reply_to, bot, &token)
                    .await
                {
                    let mut to_delete = Vec::new();
                    if let Some(outgoing_id) = edit_outgoing_msg_id.filter(|id| *id > 0) {
                        to_delete.push(outgoing_id);
                    }
                    if sent.message_id > 0 {
                        self.update_session_message_ref(&session_id, Some(sent.message_id), None);
                        if let Some(prev_mid) = self.replace_active_inline(
                            chat_id,
                            &session_id,
                            self.config.core_info().auto_clean_ui,
                        ) && prev_mid != sent.message_id
                            && !to_delete.contains(&prev_mid)
                        {
                            to_delete.push(prev_mid);
                        }
                    }
                    if !to_delete.is_empty()
                        && let Err(err) = self
                            .telegram
                            .delete_messages(chat_id, &to_delete, true)
                            .await
                    {
                        tracing::warn!(chat_id, ?to_delete, error = %err, "failed to delete command/previous UI messages");
                    }
                    return Ok(session_id);
                }
            }
        }

        // Text mode (`--simple`, no companion bot, no interactive buttons, or inline fallback).
        let text_rendered = self.render_text_view(&view);
        let session = UiSession {
            id: session_id.clone(),
            module_id: module_id.to_string(),
            owner_user_id,
            chat_id,
            message_id: None,
            inline_message_id: None,
            view,
            rendered_text: text_rendered.clone(),
            buttons: Vec::new(),
            created_at: Instant::now(),
        };
        self.insert_session(session);

        let opts = SendOptions {
            reply_to,
            parse_html: false,
            disable_preview: true,
            silent: false,
        };
        if let Some(msg_id) = edit_outgoing_msg_id {
            self.telegram
                .edit_message(chat_id, msg_id, &text_rendered, opts, None)
                .await?;
            self.update_session_message_ref(&session_id, Some(msg_id), None);
        } else {
            let sent = self
                .telegram
                .send_message(chat_id, &text_rendered, opts, None)
                .await?;
            self.update_session_message_ref(&session_id, Some(sent.message_id), None);
        }

        Ok(session_id)
    }

    pub async fn edit_view(&self, session_id: &str, view: UiView) -> Result<()> {
        let (rendered_text, buttons) = self.render_view(&view);
        let (chat_id, msg_id, inline_msg_id) = {
            let mut guard = self.state.write().expect("ui state lock");
            let sess = guard
                .sessions
                .get_mut(session_id)
                .ok_or_else(|| CoreError::Ui(format!("session '{session_id}' expired")))?;
            if sess.rendered_text == rendered_text && sess.buttons == buttons {
                sess.view = view;
                return Ok(());
            }
            sess.view = view;
            sess.rendered_text = rendered_text.clone();
            sess.buttons = buttons.clone();
            (
                sess.chat_id,
                sess.message_id,
                sess.inline_message_id.clone(),
            )
        };

        let compiled = self.compile_buttons(session_id, &buttons);
        if let Some(inline_id) = inline_msg_id {
            self.telegram
                .edit_inline_message(&inline_id, &rendered_text, &compiled)
                .await?;
        } else if let Some(mid) = msg_id {
            let opts = SendOptions {
                disable_preview: true,
                ..Default::default()
            };
            self.telegram
                .edit_message(chat_id, mid, &rendered_text, opts, Some(&compiled))
                .await?;
        }
        Ok(())
    }

    pub async fn close_session(&self, session_id: &str) -> Result<()> {
        let sess = {
            let mut guard = self.state.write().expect("ui state lock");
            Self::remove_session_locked(&mut guard, session_id)
        };
        let Some(sess) = sess else {
            return Ok(());
        };
        // Delete the UI message when chat + message_id are known (including inline menus sent via SendInlineBotResult).
        if sess.chat_id != 0
            && let Some(msg_id) = sess.message_id.filter(|id| *id > 0)
            && self
                .telegram
                .delete_messages(sess.chat_id, &[msg_id], true)
                .await
                .is_ok()
        {
            return Ok(());
        }
        // Pure inline query messages opened without a chat message_id cannot be deleted via Bot API;
        // fall back to clearing the buttons and showing a compact closed notice.
        if let Some(inline_id) = sess.inline_message_id {
            let closed = self.render_closed_notice();
            self.telegram
                .edit_inline_message(&inline_id, &closed, &[])
                .await?;
        }
        Ok(())
    }

    pub fn bind_inline_message_id(&self, session_id: &str, inline_message_id: String) {
        self.update_session_message_ref(session_id, None, Some(inline_message_id));
    }

    pub fn bind_message_ref(
        &self,
        session_id: &str,
        chat_id: Option<i64>,
        message_id: Option<i32>,
    ) {
        let mut guard = self.state.write().expect("ui state lock");
        if let Some(sess) = guard.sessions.get_mut(session_id) {
            if sess.chat_id == 0
                && let Some(cid) = chat_id.filter(|id| *id != 0)
            {
                sess.chat_id = cid;
            }
            if sess.message_id.is_none()
                && let Some(mid) = message_id.filter(|id| *id > 0)
            {
                sess.message_id = Some(mid);
            }
        }
    }

    pub fn prepare_inline_session_result(&self, query: &str) -> Option<CompiledInlineResult> {
        let session_id = query.strip_prefix("xiks_ui:")?.trim();
        let sess = self.get_session(session_id)?;
        let compiled_rows = self.compile_buttons(session_id, &sess.buttons);
        Some(CompiledInlineResult {
            id: format!("ui_{session_id}"),
            title: view_title(&sess.view),
            description: Some("Xiks Interactive Menu".into()),
            thumb_url: None,
            content: sess.rendered_text,
            rows: compiled_rows,
        })
    }

    pub fn compile_inline_results(
        &self,
        module_id: &str,
        owner_user_id: i64,
        items: &[InlineResultItem],
    ) -> Vec<CompiledInlineResult> {
        items
            .iter()
            .map(|item| {
                let session_id = self.alloc_token("iq");
                let sess = UiSession {
                    id: session_id.clone(),
                    module_id: module_id.to_string(),
                    owner_user_id,
                    chat_id: 0,
                    message_id: None,
                    inline_message_id: None,
                    view: UiView::Form(FormView {
                        title: item.title.clone(),
                        subtitle: item.description.clone(),
                        body: item.content.clone(),
                        rows: item.rows.clone(),
                        footer: None,
                    }),
                    rendered_text: item.content.clone(),
                    buttons: item.rows.clone(),
                    created_at: Instant::now(),
                };
                self.insert_session(sess);
                let rows = self.compile_buttons(&session_id, &item.rows);
                CompiledInlineResult {
                    id: item.id.clone(),
                    title: item.title.clone(),
                    description: item.description.clone(),
                    thumb_url: item.thumb_url.clone(),
                    content: item.content.clone(),
                    rows,
                }
            })
            .collect()
    }

    pub fn resolve_token(&self, token_data: &str) -> Option<(UiSession, UiButtonAction)> {
        let guard = self.state.read().expect("ui state lock");
        let TokenTarget::Button { session_id, action } = guard.tokens.get(token_data)?;
        let session = guard.sessions.get(session_id)?.clone();
        Some((session, action.clone()))
    }

    pub fn get_session(&self, session_id: &str) -> Option<UiSession> {
        self.state
            .read()
            .expect("ui state lock")
            .sessions
            .get(session_id)
            .cloned()
    }

    pub fn set_pending_prompt(&self, prompt: PendingPrompt) {
        let mut guard = self.state.write().expect("ui state lock");
        guard
            .prompts
            .insert((prompt.chat_id, prompt.user_id), prompt);
    }

    pub fn take_pending_prompt(&self, chat_id: i64, user_id: i64) -> Option<PendingPrompt> {
        let mut guard = self.state.write().expect("ui state lock");
        let prompt = guard.prompts.remove(&(chat_id, user_id))?;
        if prompt.created_at.elapsed() <= PROMPT_TTL {
            Some(prompt)
        } else {
            None
        }
    }

    pub fn clear_pending_prompt(&self, chat_id: i64, user_id: i64, module_id: &str) -> bool {
        let mut guard = self.state.write().expect("ui state lock");
        if guard
            .prompts
            .get(&(chat_id, user_id))
            .is_some_and(|p| p.module_id == module_id)
        {
            guard.prompts.remove(&(chat_id, user_id));
            true
        } else {
            false
        }
    }

    pub fn has_pending_prompt(&self, chat_id: i64, user_id: i64, module_id: &str) -> bool {
        let mut guard = self.state.write().expect("ui state lock");
        if let Some(prompt) = guard.prompts.get(&(chat_id, user_id)) {
            if prompt.created_at.elapsed() > PROMPT_TTL {
                guard.prompts.remove(&(chat_id, user_id));
                return false;
            }
            return prompt.module_id == module_id;
        }
        false
    }

    pub async fn answer_smart(
        &self,
        chat_id: i64,
        source_msg_id: i32,
        is_outgoing: bool,
        content: &RichText,
        opts: SendOptions,
    ) -> Result<SentMessage> {
        if is_outgoing {
            self.telegram
                .edit_message(chat_id, source_msg_id, content, opts, None)
                .await?;
            Ok(SentMessage {
                chat_id,
                message_id: source_msg_id,
            })
        } else {
            let mut reply_opts = opts;
            if reply_opts.reply_to.is_none() {
                reply_opts.reply_to = Some(source_msg_id);
            }
            self.telegram
                .send_message(chat_id, content, reply_opts, None)
                .await
        }
    }

    pub async fn answer_callback(
        &self,
        callback_id: &str,
        text: Option<&str>,
        alert: bool,
    ) -> Result<()> {
        self.telegram
            .answer_callback(callback_id, text, alert)
            .await
    }

    pub fn verify_actor(&self, actor_user_id: i64, session_owner_id: i64) -> Result<()> {
        self.security
            .check_ui_actor(actor_user_id, session_owner_id)
    }

    pub fn compile_buttons(
        &self,
        session_id: &str,
        rows: &[Vec<UiButton>],
    ) -> Vec<Vec<CompiledButton>> {
        let mut out = Vec::with_capacity(rows.len());
        let mut guard = self.state.write().expect("ui state lock");
        for row in rows {
            let mut compiled_row = Vec::with_capacity(row.len());
            for btn in row {
                let action = match &btn.action {
                    UiButtonAction::Url { url } => CompiledButtonAction::Url(url.clone()),
                    UiButtonAction::SwitchInline {
                        query,
                        current_chat,
                    } => CompiledButtonAction::SwitchInline {
                        query: query.clone(),
                        current_chat: *current_chat,
                    },
                    UiButtonAction::Callback { .. } | UiButtonAction::Builtin(_) => {
                        let tok = self.alloc_token("b");
                        debug_assert!(tok.len() <= 64);
                        guard.tokens.insert(
                            tok.clone(),
                            TokenTarget::Button {
                                session_id: session_id.to_string(),
                                action: btn.action.clone(),
                            },
                        );
                        CompiledButtonAction::CallbackData(tok)
                    }
                };
                compiled_row.push(CompiledButton {
                    text: btn.text.clone(),
                    emoji_id: btn.emoji_id,
                    style: btn.style,
                    action,
                });
            }
            if !compiled_row.is_empty() {
                out.push(compiled_row);
            }
        }
        out
    }

    fn render_closed_notice(&self) -> RichText {
        let theme = self.active_theme();
        let mut rb = RichBuilder::new();
        theme.icons.ok.push_to(&mut rb);
        rb.text(" ").italic("Меню закрыто");
        rb.build()
    }

    fn alloc_token(&self, prefix: &str) -> String {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("x:{prefix}{id:x}")
    }

    fn remove_session_locked(guard: &mut UiState, session_id: &str) -> Option<UiSession> {
        guard.tokens.retain(|_, target| match target {
            TokenTarget::Button {
                session_id: sid, ..
            } => sid != session_id,
        });
        guard
            .active_inline_by_chat
            .retain(|_, sid| sid != session_id);
        guard.sessions.remove(session_id)
    }

    fn replace_active_inline(
        &self,
        chat_id: i64,
        new_session_id: &str,
        auto_clean: bool,
    ) -> Option<i32> {
        if chat_id == 0 {
            return None;
        }
        let mut guard = self.state.write().expect("ui state lock");
        let prev_sid = guard
            .active_inline_by_chat
            .insert(chat_id, new_session_id.to_string())?;
        if prev_sid == new_session_id || !auto_clean {
            return None;
        }
        let prev_sess = Self::remove_session_locked(&mut guard, &prev_sid)?;
        if prev_sess.chat_id == chat_id {
            prev_sess.message_id.filter(|id| *id > 0)
        } else {
            None
        }
    }

    fn insert_session(&self, session: UiSession) {
        let mut guard = self.state.write().expect("ui state lock");
        let id = session.id.clone();
        guard.sessions.insert(id.clone(), session);
        guard.session_order.push_back(id);
        while guard.session_order.len() > MAX_SESSIONS {
            if let Some(evicted) = guard.session_order.pop_front() {
                Self::remove_session_locked(&mut guard, &evicted);
            }
        }
    }

    fn update_session_message_ref(
        &self,
        session_id: &str,
        message_id: Option<i32>,
        inline_message_id: Option<String>,
    ) {
        let mut guard = self.state.write().expect("ui state lock");
        if let Some(sess) = guard.sessions.get_mut(session_id) {
            if message_id.is_some() {
                sess.message_id = message_id;
            }
            if inline_message_id.is_some() {
                sess.inline_message_id = inline_message_id;
            }
        }
    }
}

fn view_title(view: &UiView) -> String {
    match view {
        UiView::Form(f) => f.title.clone(),
        UiView::PagedList(l) => l.title.clone(),
        UiView::Card(c) => c.title.clone(),
        UiView::Gallery(g) => g.title.clone(),
    }
}

pub fn render_with_theme(
    theme: &ThemeSpec,
    lang: &str,
    view: &UiView,
) -> (RichText, Vec<Vec<UiButton>>) {
    match view {
        UiView::Form(form) => (render_form(theme, form), form.rows.clone()),
        UiView::Card(card) => (render_card(theme, card), card.rows.clone()),
        UiView::PagedList(list) => render_paged_list_with_mode(theme, lang, list, true),
        UiView::Gallery(gallery) => render_gallery_with_mode(theme, lang, gallery, true),
    }
}

pub fn render_text_with_theme(theme: &ThemeSpec, lang: &str, view: &UiView) -> RichText {
    match view {
        UiView::Form(form) => render_form(theme, form),
        UiView::Card(card) => render_card(theme, card),
        UiView::PagedList(list) => render_paged_list_with_mode(theme, lang, list, false).0,
        UiView::Gallery(gallery) => render_gallery_with_mode(theme, lang, gallery, false).0,
    }
}

fn render_header(
    rb: &mut RichBuilder,
    theme: &ThemeSpec,
    badge: &xiks_types::IconBadge,
    title: &str,
) {
    match theme.frame {
        FrameStyle::RoundedBox => {
            rb.text("╭─ ");
            badge.push_to(rb);
            rb.text(" ").bold(title).newline();
        }
        FrameStyle::MinimalBar | FrameStyle::ExpandableCard | FrameStyle::Blockquote => {
            rb.text(&theme.accent_bar).text(" ");
            badge.push_to(rb);
            rb.text(" ").bold(title).newline();
        }
        FrameStyle::Clean => {
            badge.push_to(rb);
            rb.text(" ").bold(title).newline();
        }
    }
}

fn render_footer(rb: &mut RichBuilder, theme: &ThemeSpec, footer: Option<&str>) {
    match theme.frame {
        FrameStyle::RoundedBox => {
            if let Some(f) = footer {
                rb.text("╰─ ").italic(f);
            } else {
                rb.text("╰").text(&theme.divider);
            }
        }
        _ => {
            if let Some(f) = footer {
                rb.text(&theme.divider).newline().italic(f);
            }
        }
    }
}

fn render_form(theme: &ThemeSpec, form: &FormView) -> RichText {
    let mut rb = RichBuilder::new();
    render_header(&mut rb, theme, &theme.icons.star, &form.title);
    if let Some(sub) = &form.subtitle {
        rb.italic(sub).newline();
    }
    rb.text(&theme.divider).newline();
    let body = form.body.trimmed();
    if matches!(theme.frame, FrameStyle::Blockquote) {
        if !body.is_empty() {
            rb.blockquote(false, |inner| {
                inner.append_rich(&body);
            });
        }
    } else {
        rb.append_rich(&body);
    }
    if form.footer.is_some() || matches!(theme.frame, FrameStyle::RoundedBox) {
        rb.newline();
        render_footer(&mut rb, theme, form.footer.as_deref());
    }
    rb.build().trimmed()
}

fn render_card(theme: &ThemeSpec, card: &CardView) -> RichText {
    let badge = match card.status {
        CardStatus::Info => &theme.icons.info,
        CardStatus::Success => &theme.icons.ok,
        CardStatus::Warning => &theme.icons.warn,
        CardStatus::Error => &theme.icons.err,
        CardStatus::Loading => &theme.icons.wait,
        CardStatus::Config => &theme.icons.config,
    };

    let mut rb = RichBuilder::new();
    render_header(&mut rb, theme, badge, &card.title);
    rb.text(&theme.divider).newline();

    if let Some(desc) = &card.description {
        let trimmed_desc = desc.trimmed();
        if !trimmed_desc.is_empty() {
            rb.append_rich(&trimmed_desc).newline();
        }
    }

    for field in &card.fields {
        rb.text(&theme.bullet)
            .text(" ")
            .bold(&field.label)
            .text(": ");
        if field.code {
            rb.code(&field.value);
        } else {
            rb.text(&field.value);
        }
        rb.newline();
    }

    if let Some(details) = &card.collapsible_details {
        let trimmed_details = details.trimmed();
        if !trimmed_details.is_empty() {
            let collapsed = matches!(theme.frame, FrameStyle::ExpandableCard);
            rb.blockquote(collapsed, |inner| {
                inner.append_rich(&trimmed_details);
            })
            .newline();
        }
    }

    if matches!(theme.frame, FrameStyle::RoundedBox) {
        render_footer(&mut rb, theme, None);
    }

    rb.build().trimmed()
}

fn render_paged_list_with_mode(
    theme: &ThemeSpec,
    lang: &str,
    list: &PagedListView,
    paginate: bool,
) -> (RichText, Vec<Vec<UiButton>>) {
    let per_page = list.per_page.max(1) as usize;
    let total_items = list.items.len();
    let total_pages = total_items.div_ceil(per_page).max(1) as u32;
    let page = list.page.min(total_pages - 1);
    let slice = if paginate {
        let start = (page as usize) * per_page;
        let end = (start + per_page).min(total_items);
        if start < total_items {
            &list.items[start..end]
        } else {
            &[]
        }
    } else {
        list.items.as_slice()
    };

    let mut rb = RichBuilder::new();
    render_header(&mut rb, theme, &theme.icons.module, &list.title);
    if let Some(header) = &list.header {
        let trimmed_header = header.trimmed();
        if !trimmed_header.is_empty() {
            rb.append_rich(&trimmed_header).newline();
        }
    }
    rb.text(&theme.divider).newline();

    if slice.is_empty() {
        let empty_msg = if lang.starts_with("ru") {
            "Список пуст"
        } else {
            "Nothing here yet"
        };
        rb.italic(empty_msg).newline();
    } else {
        for entry in slice {
            rb.text(&theme.bullet).text(" ");
            if let Some(badge) = &entry.badge {
                rb.text(badge).text(" ");
            }
            rb.bold(&entry.title);
            if let Some(sub) = &entry.subtitle {
                rb.text(" — ").italic(sub);
            }
            rb.newline();
        }
    }

    let page_footer = if paginate && total_pages > 1 {
        Some(format!(
            "{} {}/{}",
            if lang.starts_with("ru") {
                "Стр."
            } else {
                "Page"
            },
            page + 1,
            total_pages
        ))
    } else if !paginate && total_items > 0 {
        Some(format!(
            "{}: {}",
            if lang.starts_with("ru") {
                "Всего"
            } else {
                "Total"
            },
            total_items
        ))
    } else {
        None
    };
    if page_footer.is_some() || matches!(theme.frame, FrameStyle::RoundedBox) {
        render_footer(&mut rb, theme, page_footer.as_deref());
    }

    if !paginate {
        return (rb.build().trimmed(), Vec::new());
    }

    // Build interactive buttons grid.
    let cols = list.columns.max(1) as usize;
    let mut rows: Vec<Vec<UiButton>> = Vec::new();
    let mut current_row: Vec<UiButton> = Vec::new();
    for entry in slice {
        if let Some(btn) = &entry.button {
            current_row.push(btn.clone());
            if current_row.len() >= cols {
                rows.push(std::mem::take(&mut current_row));
            }
        }
    }
    if !current_row.is_empty() {
        rows.push(current_row);
    }

    rows.extend(list.extra_rows.clone());

    let mut nav_row = Vec::new();
    if total_pages > 1 {
        let prev_page = if page == 0 { total_pages - 1 } else { page - 1 };
        let next_page = (page + 1) % total_pages;
        nav_row.push(UiButton::builtin(
            theme.icons.prev.fallback.clone(),
            BuiltinAction::Page { page: prev_page },
        ));
        nav_row.push(UiButton::builtin(
            format!("{}/{}", page + 1, total_pages),
            BuiltinAction::Refresh,
        ));
        nav_row.push(UiButton::builtin(
            theme.icons.next.fallback.clone(),
            BuiltinAction::Page { page: next_page },
        ));
    }
    nav_row.push(
        UiButton::builtin(
            format!(
                "{} {}",
                theme.icons.close.fallback,
                if lang.starts_with("ru") {
                    "Закрыть"
                } else {
                    "Close"
                }
            ),
            BuiltinAction::Close,
        )
        .with_style(ButtonStyle::Danger),
    );
    rows.push(nav_row);

    (rb.build().trimmed(), rows)
}

fn render_gallery_with_mode(
    theme: &ThemeSpec,
    lang: &str,
    gallery: &GalleryView,
    paginate: bool,
) -> (RichText, Vec<Vec<UiButton>>) {
    let total = gallery.slides.len();
    let mut rb = RichBuilder::new();
    render_header(&mut rb, theme, &theme.icons.star, &gallery.title);
    rb.text(&theme.divider).newline();

    if !paginate {
        if gallery.slides.is_empty() {
            rb.italic("Empty gallery").newline();
        } else {
            for (i, slide) in gallery.slides.iter().enumerate() {
                rb.bold(&format!("[{}/{}] ", i + 1, total));
                if !slide.caption.is_empty() {
                    rb.append_rich(&slide.caption).text(" — ");
                }
                rb.link("Media", &slide.media_url).newline();
            }
        }
        render_footer(&mut rb, theme, Some(&format!("{total}/{total}")));
        return (rb.build(), Vec::new());
    }

    let idx = if total == 0 { 0 } else { gallery.index % total };
    if let Some(slide) = gallery.slides.get(idx) {
        let cap = slide.caption.trimmed();
        if !cap.is_empty() {
            rb.append_rich(&cap).newline();
        }
        rb.link("Media", &slide.media_url).newline();
    } else {
        rb.italic("Empty gallery").newline();
    }
    let footer = format!("{}/{}", if total == 0 { 0 } else { idx + 1 }, total);
    render_footer(&mut rb, theme, Some(&footer));

    let mut rows = gallery.extra_rows.clone();
    let mut nav = Vec::new();
    if total > 1 {
        let prev = if idx == 0 { total - 1 } else { idx - 1 };
        let next = (idx + 1) % total;
        nav.push(UiButton::builtin(
            theme.icons.prev.fallback.clone(),
            BuiltinAction::Page { page: prev as u32 },
        ));
        nav.push(UiButton::builtin(footer, BuiltinAction::Refresh));
        nav.push(UiButton::builtin(
            theme.icons.next.fallback.clone(),
            BuiltinAction::Page { page: next as u32 },
        ));
    }
    nav.push(UiButton::builtin(
        format!(
            "{} {}",
            theme.icons.close.fallback,
            if lang.starts_with("ru") {
                "Закрыть"
            } else {
                "Close"
            }
        ),
        BuiltinAction::Close,
    ));
    rows.push(nav);

    (rb.build().trimmed(), rows)
}
