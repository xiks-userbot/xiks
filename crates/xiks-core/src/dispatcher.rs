use crate::config::ConfigManager;
use crate::error::Result;
use crate::plugin::{IoCapture, ModuleRegistry};
use crate::security::SecurityManager;
use crate::ui::{PendingPromptKind, UiEngine};
use regex::Regex;
use std::collections::BTreeMap;
use std::sync::Arc;
use xiks_types::{
    BuiltinAction, ButtonStyle, CallbackEvent, CardField, CardStatus, CardView, CommandInvocation,
    CommandSpec, FlagSpec, FormView, IncomingMessage, InlineQueryEvent, ModuleManifest,
    PagedListView, RichBuilder, RichText, SendOptions, UiButton, UiButtonAction, UiView,
    WatcherFilter,
};

pub struct Dispatcher {
    config: ConfigManager,
    security: SecurityManager,
    ui: UiEngine,
    registry: Arc<ModuleRegistry>,
}

impl Dispatcher {
    pub fn ui(&self) -> &UiEngine {
        &self.ui
    }

    pub fn new(
        config: ConfigManager,
        security: SecurityManager,
        ui: UiEngine,
        registry: Arc<ModuleRegistry>,
    ) -> Self {
        Self {
            config,
            security,
            ui,
            registry,
        }
    }

    pub async fn dispatch_message(&self, mut msg: IncomingMessage) -> Result<()> {
        // Normalize owner messages (e.g. Saved Messages or multi-device updates where MTProto `out` is false)
        // so owner commands delete/replace cleanly instead of drawing inline replies to themselves.
        msg.normalize_owner(self.config.core_info().owner_id);

        // 1. Check if this message answers an interactive config prompt.
        if let Some(sender_id) = msg.sender_id
            && let Some(prompt) = self.ui.take_pending_prompt(msg.chat_id, sender_id)
        {
            return self.handle_prompt_reply(&msg, prompt).await;
        }

        // 2. Parse optional shell pipeline (`cmd1 | cmd2 | ...`) starting with an active prefix.
        let prefixes = self.config.core_info().prefixes;
        let stages = parse_pipeline(&prefixes, &msg);
        let is_command = !stages.is_empty();

        if !stages.is_empty() {
            let mut next_stdin: Option<String> = None;
            let total_stages = stages.len();

            for (idx, mut inv) in stages.into_iter().enumerate() {
                let is_last = idx + 1 == total_stages;
                inv.stdin = next_stdin.take();
                inv.piped = !is_last;

                let Some((module_id, cmd_spec)) = self.registry.resolve_command(&inv.command)
                else {
                    if idx > 0 {
                        self.send_error_card(
                            &msg,
                            "Pipe Error",
                            &format!("Команда `{}` не найдена в цепочке пайпа", inv.command),
                        )
                        .await;
                    }
                    break;
                };

                reparse_invocation_with_flags(&mut inv, &cmd_spec.flags);

                if let Err(err) = self.security.check_command(
                    &module_id,
                    &cmd_spec.name,
                    &cmd_spec.security,
                    &msg,
                ) {
                    tracing::info!(
                        chat_id = msg.chat_id,
                        sender_id = ?msg.sender_id,
                        is_outgoing = msg.is_outgoing,
                        command = %cmd_spec.name,
                        command_access = %self.config.core_info().command_access.as_str(),
                        reason = %err,
                        "command rejected by security policy"
                    );
                    // Silently ignore unauthorized incoming attempts from strangers unless owner/sudo.
                    if msg.is_outgoing {
                        self.send_error_card(&msg, "Access Denied", &err.to_string())
                            .await;
                    }
                    break;
                }

                if !msg.is_outgoing {
                    tracing::info!(
                        chat_id = msg.chat_id,
                        sender_id = ?msg.sender_id,
                        command = %cmd_spec.name,
                        module = %module_id,
                        "dispatching incoming command"
                    );
                }

                let Some((driver, host)) = self.registry.module_handle(&module_id) else {
                    break;
                };

                let outgoing_cmd = msg.is_outgoing.then_some((msg.chat_id, msg.message_id));
                let capture = Arc::new(IoCapture::new_for_command(
                    inv.piped,
                    inv.is_simple_requested(),
                    outgoing_cmd,
                ));
                let host_with_io = host.with_io_capture(Arc::clone(&capture));

                if inv.is_help_requested() {
                    let help_view =
                        self.build_command_help_view(driver.manifest(), &cmd_spec, &inv);
                    if inv.piped {
                        capture.push(self.ui.render_text_view(&help_view));
                    } else {
                        let mode = host_with_io.resolved_output_mode(&inv);
                        let owner_user_id = msg
                            .sender_id
                            .unwrap_or_else(|| self.config.core_info().owner_id);
                        let (reply_to, edit_outgoing) = if msg.is_outgoing {
                            (None, Some(msg.message_id))
                        } else {
                            (Some(msg.message_id), None)
                        };
                        if let Err(err) = self
                            .ui
                            .send_view_with_mode(
                                &module_id,
                                owner_user_id,
                                msg.chat_id,
                                reply_to,
                                edit_outgoing,
                                help_view,
                                mode,
                            )
                            .await
                        {
                            self.send_error_card(
                                &msg,
                                &format!("{} • {}", driver.manifest().name, cmd_spec.name),
                                &err.to_string(),
                            )
                            .await;
                            break;
                        }
                    }
                } else if let Err(err) = driver.on_command(&host_with_io, &inv).await {
                    self.send_error_card(
                        &msg,
                        &format!("{} • {}", driver.manifest().name, cmd_spec.name),
                        &err.to_string(),
                    )
                    .await;
                    break;
                }

                if inv.piped {
                    next_stdin = Some(capture.take_plain());
                } else if let Some(out_rich) = capture.take_rich() {
                    let _ = self
                        .ui
                        .answer_smart(
                            msg.chat_id,
                            msg.message_id,
                            msg.is_outgoing,
                            &out_rich,
                            SendOptions {
                                disable_preview: true,
                                ..Default::default()
                            },
                        )
                        .await;
                } else if capture.was_written() {
                    let lang = self.config.core_info().language;
                    let empty_notice = if lang.starts_with("ru") {
                        "∅ (пустой вывод)"
                    } else {
                        "∅ (empty output)"
                    };
                    let _ = self
                        .ui
                        .answer_smart(
                            msg.chat_id,
                            msg.message_id,
                            msg.is_outgoing,
                            &RichText::plain(empty_notice),
                            SendOptions::default(),
                        )
                        .await;
                }
            }
        }

        // 3. Run watchers across active modules.
        for (driver, host) in self.registry.active_modules() {
            for watcher in &driver.manifest().watchers {
                if watcher_matches(&watcher.filter, &msg, is_command)
                    && let Err(err) = driver.on_watcher(&host, &msg).await
                {
                    tracing::warn!(
                        module = %driver.manifest().id,
                        watcher = %watcher.id,
                        error = %err,
                        "watcher execution error"
                    );
                }
            }
        }

        Ok(())
    }

    pub async fn dispatch_callback(&self, mut cb: CallbackEvent) -> Result<()> {
        let Some((session, action)) = self.ui.resolve_token(&cb.payload) else {
            let _ = self
                .ui
                .answer_callback(&cb.callback_id, Some("Сессия меню устарела"), true)
                .await;
            return Ok(());
        };

        if let Err(err) = self.ui.verify_actor(cb.user_id, session.owner_user_id) {
            let _ = self
                .ui
                .answer_callback(&cb.callback_id, Some(&err.to_string()), true)
                .await;
            return Ok(());
        }

        if let Some(inline_id) = &cb.inline_message_id {
            self.ui
                .bind_inline_message_id(&session.id, inline_id.clone());
        }
        self.ui
            .bind_message_ref(&session.id, cb.chat_id, cb.message_id);
        cb.session_id = session.id.clone();
        if cb.chat_id.is_none() && session.chat_id != 0 {
            cb.chat_id = Some(session.chat_id);
        }
        if cb.message_id.is_none() && session.message_id.is_some() {
            cb.message_id = session.message_id;
        }

        match action {
            UiButtonAction::Callback { id, payload } => {
                if let Some((driver, host)) = self.registry.module_handle(&session.module_id) {
                    let mut module_cb = cb.clone();
                    module_cb.payload =
                        serde_json::json!({ "id": id, "payload": payload }).to_string();
                    if let Err(err) = driver.on_callback(&host, &module_cb).await {
                        let _ = self
                            .ui
                            .answer_callback(&cb.callback_id, Some(&err.to_string()), true)
                            .await;
                    }
                }
            }
            UiButtonAction::Builtin(builtin) => {
                self.dispatch_builtin_action(&cb, &session.id, &session.view, builtin)
                    .await?;
            }
            UiButtonAction::Url { .. } | UiButtonAction::SwitchInline { .. } => {}
        }

        Ok(())
    }

    pub async fn dispatch_inline_query(&self, iq: InlineQueryEvent) -> Result<()> {
        if let Some(compiled) = self.ui.prepare_inline_session_result(&iq.query) {
            if self
                .ui
                .verify_actor(iq.user_id, self.config.core_info().owner_id)
                .is_err()
            {
                return Ok(());
            }
            return self
                .ui
                .compile_and_send_prepared_inline(iq.query_id, compiled)
                .await;
        }

        for (driver, host) in self.registry.active_modules() {
            for handler in &driver.manifest().inline_handlers {
                if handler.prefix.is_empty() || iq.query.starts_with(&handler.prefix) {
                    driver.on_inline_query(&host, &iq).await?;
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    async fn dispatch_builtin_action(
        &self,
        cb: &CallbackEvent,
        session_id: &str,
        current_view: &UiView,
        builtin: BuiltinAction,
    ) -> Result<()> {
        match builtin {
            BuiltinAction::Close => {
                let _ = self.ui.answer_callback(&cb.callback_id, None, false).await;
                self.ui.close_session(session_id).await?;
            }
            BuiltinAction::Refresh => {
                self.ui.edit_view(session_id, current_view.clone()).await?;
                let _ = self
                    .ui
                    .answer_callback(&cb.callback_id, Some("Обновлено"), false)
                    .await;
            }
            BuiltinAction::Page { page } => {
                let mut next_view = current_view.clone();
                match &mut next_view {
                    UiView::PagedList(list) => list.page = page,
                    UiView::Gallery(gal) => gal.index = page as usize,
                    _ => {}
                }
                self.ui.edit_view(session_id, next_view).await?;
                let _ = self.ui.answer_callback(&cb.callback_id, None, false).await;
            }
            BuiltinAction::OpenHelp { .. } => {
                self.route_builtin_to("core.help", cb, &builtin).await?;
            }
            BuiltinAction::OpenConfig { .. }
            | BuiltinAction::ToggleConfig { .. }
            | BuiltinAction::StepConfig { .. }
            | BuiltinAction::SelectChoice { .. }
            | BuiltinAction::PromptConfig { .. }
            | BuiltinAction::ResetConfig { .. }
            | BuiltinAction::SetTheme { .. }
            | BuiltinAction::Back => {
                // Route Back to whichever module owns the session (`core.help` or `core.config` or `core.loader`).
                let target = match builtin {
                    BuiltinAction::Back => self
                        .ui
                        .get_session(session_id)
                        .map(|s| s.module_id)
                        .unwrap_or_else(|| "core.help".into()),
                    _ => "core.config".into(),
                };
                self.route_builtin_to(&target, cb, &builtin).await?;
            }
            BuiltinAction::ToggleModule { .. } | BuiltinAction::UnloadModule { .. } => {
                self.route_builtin_to("core.loader", cb, &builtin).await?;
            }
        }
        Ok(())
    }

    async fn route_builtin_to(
        &self,
        module_id: &str,
        cb: &CallbackEvent,
        action: &BuiltinAction,
    ) -> Result<()> {
        if let Some((driver, host)) = self.registry.module_handle(module_id) {
            let mut forwarded = cb.clone();
            forwarded.payload = serde_json::to_string(action)?;
            driver.on_callback(&host, &forwarded).await?;
        } else {
            let _ = self
                .ui
                .answer_callback(
                    &cb.callback_id,
                    Some(&format!("Модуль {module_id} не активен")),
                    true,
                )
                .await;
        }
        Ok(())
    }

    async fn handle_prompt_reply(
        &self,
        msg: &IncomingMessage,
        prompt: crate::ui::PendingPrompt,
    ) -> Result<()> {
        match prompt.kind {
            PendingPromptKind::ConfigValue { config_key } => {
                if msg.text.trim().eq_ignore_ascii_case("cancel")
                    || msg.text.trim().eq_ignore_ascii_case("/cancel")
                {
                    let _ = self
                        .ui
                        .answer_smart(
                            msg.chat_id,
                            msg.message_id,
                            msg.is_outgoing,
                            &RichText::plain("Отменено."),
                            SendOptions::default(),
                        )
                        .await;
                    return Ok(());
                }

                match self
                    .config
                    .set_from_text(&prompt.module_id, &config_key, &msg.text)
                {
                    Ok(new_val) => {
                        let _ = self
                            .registry
                            .notify_config_changed(&prompt.module_id, &config_key, &new_val)
                            .await;
                        if let Some((driver, host)) = self.registry.module_handle("core.config") {
                            let fake_cb = CallbackEvent {
                                session_id: prompt.ui_session_id.clone(),
                                callback_id: String::new(),
                                payload: serde_json::to_string(&BuiltinAction::OpenConfig {
                                    module_id: Some(prompt.module_id.clone()),
                                    key: Some(config_key.clone()),
                                    page: 0,
                                })?,
                                user_id: prompt.user_id,
                                chat_id: Some(msg.chat_id),
                                message_id: Some(msg.message_id),
                                is_inline: false,
                                inline_message_id: None,
                            };
                            let _ = driver.on_callback(&host, &fake_cb).await;
                        }
                        if let Some(prompt_mid) = prompt.prompt_message_id {
                            let _ = self
                                .ui
                                .delete_messages_best_effort(
                                    msg.chat_id,
                                    &[prompt_mid, msg.message_id],
                                )
                                .await;
                        }
                    }
                    Err(err) => {
                        self.send_error_card(
                            msg,
                            &format!("Ошибка валидации {config_key}"),
                            &err.to_string(),
                        )
                        .await;
                    }
                }
            }
            PendingPromptKind::ModuleInput {
                callback_id,
                delete_reply,
            } => {
                if delete_reply && msg.message_id > 0 {
                    let _ = self
                        .ui
                        .delete_messages_best_effort(msg.chat_id, &[msg.message_id])
                        .await;
                }
                let is_cancel = msg.text.trim().eq_ignore_ascii_case("/cancel");
                let payload_json = if is_cancel {
                    serde_json::json!({ "id": format!("{callback_id}:cancel"), "payload": "" })
                        .to_string()
                } else {
                    serde_json::json!({ "id": callback_id, "payload": msg.text }).to_string()
                };
                if let Some((driver, host)) = self.registry.module_handle(&prompt.module_id) {
                    let module_cb = CallbackEvent {
                        session_id: prompt.ui_session_id.clone(),
                        callback_id: String::new(),
                        payload: payload_json,
                        user_id: prompt.user_id,
                        chat_id: Some(msg.chat_id),
                        message_id: Some(msg.message_id),
                        is_inline: false,
                        inline_message_id: None,
                    };
                    if let Err(err) = driver.on_callback(&host, &module_cb).await {
                        self.send_error_card(
                            msg,
                            &format!("{} • input", driver.manifest().name),
                            &err.to_string(),
                        )
                        .await;
                    }
                }
            }
        }
        Ok(())
    }

    async fn send_error_card(&self, msg: &IncomingMessage, title: &str, err_text: &str) {
        let view = UiView::Card(CardView {
            title: title.to_string(),
            status: CardStatus::Error,
            description: Some(RichText::plain(err_text)),
            fields: vec![CardField {
                label: "Hint".into(),
                value: format!(
                    "{}help",
                    self.config
                        .core_info()
                        .prefixes
                        .first()
                        .map(String::as_str)
                        .unwrap_or(".")
                ),
                code: true,
            }],
            collapsible_details: None,
            rows: Vec::new(),
        });
        let (rich, _) = self.ui.render_view(&view);
        if let Err(err) = self
            .ui
            .answer_smart(
                msg.chat_id,
                msg.message_id,
                msg.is_outgoing,
                &rich,
                SendOptions::default(),
            )
            .await
        {
            tracing::warn!(chat_id = msg.chat_id, error = %err, "failed to deliver error card");
        }
    }

    fn build_command_help_view(
        &self,
        manifest: &ModuleManifest,
        spec: &CommandSpec,
        inv: &CommandInvocation,
    ) -> UiView {
        let lang = self.config.core_info().language;
        let is_ru = lang.starts_with("ru");
        let prefix = &inv.prefix_used;

        let mut rb = RichBuilder::new();
        let summary = spec.summary.resolve(&lang);
        if !summary.is_empty() {
            rb.text(&summary).newline().newline();
        }

        let usage_text = if let Some(u) = &spec.usage {
            if u.starts_with(prefix) {
                u.clone()
            } else {
                format!("{prefix}{u}")
            }
        } else {
            let mut u = format!("{prefix}{}", spec.name);
            for arg in &spec.args {
                if arg.required {
                    u.push_str(&format!(" <{}>", arg.name));
                } else {
                    u.push_str(&format!(" [{}]", arg.name));
                }
            }
            u
        };

        rb.bold(if is_ru {
            "Использование: "
        } else {
            "Usage: "
        })
        .code(&usage_text)
        .newline();

        if !spec.aliases.is_empty() {
            let aliases = spec
                .aliases
                .iter()
                .map(|a| format!("{prefix}{a}"))
                .collect::<Vec<_>>()
                .join(", ");
            rb.bold(if is_ru { "Алиасы: " } else { "Aliases: " })
                .code(&aliases)
                .newline();
        }

        if !spec.args.is_empty() {
            rb.newline()
                .bold(if is_ru {
                    "Аргументы:"
                } else {
                    "Arguments:"
                })
                .newline();
            for arg in &spec.args {
                let marker = if arg.required {
                    format!("<{}>", arg.name)
                } else {
                    format!("[{}]", arg.name)
                };
                rb.text("  • ").code(&marker);
                let desc = arg.description.resolve(&lang);
                if !desc.is_empty() {
                    rb.text(" — ").text(&desc);
                }
                rb.newline();
            }
        }

        rb.newline()
            .bold(if is_ru { "Флаги:" } else { "Flags:" })
            .newline();
        for flag in &spec.flags {
            let mut label = format!("--{}", flag.name);
            if let Some(short) = flag.short {
                label.push_str(&format!(" (-{short})"));
            }
            if flag.takes_value {
                label.push_str(" <val>");
            }
            rb.text("  • ").code(&label);
            let desc = flag.description.resolve(&lang);
            if !desc.is_empty() {
                rb.text(" — ").text(&desc);
            }
            rb.newline();
        }
        rb.text("  • ")
            .code("--simple (-s)")
            .text(" — ")
            .text(if is_ru {
                "Текстовый вывод без интерактивного UI"
            } else {
                "Plain text output without interactive UI"
            })
            .newline();
        rb.text("  • ")
            .code("--help (-h)")
            .text(" — ")
            .text(if is_ru {
                "Показать эту справку"
            } else {
                "Show this help card"
            })
            .newline();

        rb.newline()
            .bold(if is_ru { "Пайп: " } else { "Pipe: " })
            .code(&format!("{prefix}{} | {prefix}grep <text>", spec.name));

        let theme = self.ui.active_theme();
        let rows = vec![vec![
            UiButton::builtin(
                format!(
                    "{} {}",
                    theme.icons.close.fallback,
                    if is_ru { "Закрыть" } else { "Close" }
                ),
                BuiltinAction::Close,
            )
            .with_style(ButtonStyle::Danger),
        ]];

        UiView::Form(FormView {
            title: format!(
                "{}: {}{}",
                if is_ru { "Справка" } else { "Help" },
                prefix,
                spec.name
            ),
            subtitle: Some(format!("{} • {}", manifest.name, manifest.id)),
            body: rb.build(),
            rows,
            footer: Some(format!(
                "{}: {:?} • Xiks Shell",
                if is_ru { "Доступ" } else { "Security" },
                spec.security.level
            )),
        })
    }
}

impl UiEngine {
    pub(crate) async fn compile_and_send_prepared_inline(
        &self,
        query_id: i64,
        result: crate::telegram::CompiledInlineResult,
    ) -> Result<()> {
        self.telegram_ref()
            .answer_inline_query(query_id, &[result], 0, true)
            .await
    }

    pub(crate) async fn delete_messages_best_effort(
        &self,
        chat_id: i64,
        ids: &[i32],
    ) -> Result<()> {
        let _ = self
            .telegram_ref()
            .delete_messages(chat_id, ids, true)
            .await;
        Ok(())
    }
}

impl UiEngine {
    fn telegram_ref(&self) -> &dyn crate::telegram::TelegramGateway {
        // Expose through UiEngine method without duplicating Arc fields.
        self.telegram_arc()
    }
}

/// Quote-aware command parser supporting multi-prefix triggers, aliases, positional args, and `--flags`.
pub fn parse_command(prefixes: &[String], msg: &IncomingMessage) -> Option<CommandInvocation> {
    parse_segment(prefixes, &msg.text, msg, false)
}

/// Quote-aware shell pipeline parser supporting `>cmd1 | >cmd2` and `>cmd1 | cmd2`.
/// Stage 0 must start with an active command prefix; downstream stages may repeat a prefix or omit it.
pub fn parse_pipeline(prefixes: &[String], msg: &IncomingMessage) -> Vec<CommandInvocation> {
    let raw_segments = split_pipeline_segments(&msg.text);
    if raw_segments.is_empty() {
        return Vec::new();
    }

    let Some(first) = parse_segment(prefixes, raw_segments[0], msg, false) else {
        return Vec::new();
    };
    let fallback_prefix = first.prefix_used.clone();

    let mut parsed = vec![first];
    for seg in raw_segments.iter().skip(1) {
        if seg.trim().is_empty() {
            continue;
        }
        if let Some(mut next_inv) = parse_segment(prefixes, seg, msg, true) {
            if next_inv.prefix_used.is_empty() {
                next_inv.prefix_used = fallback_prefix.clone();
            }
            parsed.push(next_inv);
        }
    }

    let total = parsed.len();
    for (idx, inv) in parsed.iter_mut().enumerate() {
        inv.piped = idx + 1 < total;
        inv.simple = inv.flags.contains_key("simple") || inv.flags.contains_key("s");
    }
    parsed
}

fn split_pipeline_segments(text: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for (idx, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch == '|' {
            segments.push(text[start..idx].trim());
            start = idx + ch.len_utf8();
        }
    }
    segments.push(text[start..].trim());
    segments
}

fn parse_segment(
    prefixes: &[String],
    raw_text: &str,
    msg: &IncomingMessage,
    allow_unprefixed: bool,
) -> Option<CommandInvocation> {
    let trimmed = raw_text.trim_start();
    if trimmed.is_empty() {
        return None;
    }

    let matched_prefix = prefixes
        .iter()
        .filter(|p| !p.is_empty() && trimmed.starts_with(p.as_str()))
        .max_by_key(|p| p.len())
        .cloned();

    let (prefix_used, rest) = match matched_prefix {
        Some(p) => (p.clone(), &trimmed[p.len()..]),
        None if allow_unprefixed => (String::new(), trimmed),
        None => return None,
    };

    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        return None;
    }

    let mut head_end = rest.len();
    for (idx, ch) in rest.char_indices() {
        if ch.is_whitespace() {
            head_end = idx;
            break;
        }
    }

    let raw_cmd = &rest[..head_end];
    // Strip optional @botusername suffix (e.g., .ping@my_bot).
    let cmd_name = raw_cmd
        .split_once('@')
        .map(|(lhs, _)| lhs)
        .unwrap_or(raw_cmd)
        .to_lowercase();
    if cmd_name.is_empty() {
        return None;
    }

    let raw_args = rest[head_end..].trim().to_string();
    let (args, flags) = tokenize_args_and_flags_with_spec(&raw_args, &[]);
    let simple = flags.contains_key("simple") || flags.contains_key("s");

    Some(CommandInvocation {
        command: cmd_name.clone(),
        alias_used: cmd_name,
        prefix_used,
        raw_args,
        args,
        flags,
        stdin: None,
        simple,
        piped: false,
        message: msg.clone(),
    })
}

fn reparse_invocation_with_flags(inv: &mut CommandInvocation, specs: &[FlagSpec]) {
    let (args, flags) = tokenize_args_and_flags_with_spec(&inv.raw_args, specs);
    inv.args = args;
    inv.flags = flags;
    inv.simple = inv.flags.contains_key("simple") || inv.flags.contains_key("s");
}

fn tokenize_args_and_flags_with_spec(
    raw: &str,
    specs: &[FlagSpec],
) -> (Vec<String>, BTreeMap<String, Option<String>>) {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for ch in raw.chars() {
        if escaped {
            if let Some(q) = quote
                && ch != q
                && ch != '\\'
            {
                current.push('\\');
            }
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quote.is_some() {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    let mut args = Vec::new();
    let mut flags: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut iter = tokens.into_iter().peekable();
    let mut stop_flags = false;

    while let Some(tok) = iter.next() {
        if stop_flags {
            args.push(tok);
            continue;
        }
        if tok == "--" {
            stop_flags = true;
            continue;
        }
        if let Some(long) = tok.strip_prefix("--")
            && !long.is_empty()
        {
            if let Some((k, v)) = long.split_once('=') {
                flags.insert(k.to_string(), Some(v.to_string()));
            } else {
                let takes_val = specs
                    .iter()
                    .find(|s| s.name == long)
                    .is_some_and(|s| s.takes_value);
                if takes_val && iter.peek().is_some_and(|next| !next.starts_with('-')) {
                    let val = iter.next();
                    flags.insert(long.to_string(), val);
                } else {
                    flags.insert(long.to_string(), None);
                }
            }
        } else if let Some(short) = tok.strip_prefix('-')
            && !short.is_empty()
            && short.chars().all(|c| c.is_ascii_alphabetic())
        {
            let chars: Vec<char> = short.chars().collect();
            for (idx, ch) in chars.iter().enumerate() {
                let matched_spec = specs.iter().find(|s| s.short == Some(*ch));
                let takes_val = matched_spec.is_some_and(|s| s.takes_value);
                let is_last_char = idx + 1 == chars.len();
                if takes_val
                    && is_last_char
                    && iter.peek().is_some_and(|next| !next.starts_with('-'))
                {
                    let val = iter.next();
                    flags.insert(ch.to_string(), val.clone());
                    if let Some(spec) = matched_spec {
                        flags.insert(spec.name.clone(), val);
                    }
                } else {
                    flags.insert(ch.to_string(), None);
                    if let Some(spec) = matched_spec {
                        flags.insert(spec.name.clone(), None);
                    }
                }
            }
        } else {
            args.push(tok);
        }
    }
    (args, flags)
}

fn watcher_matches(filter: &WatcherFilter, msg: &IncomingMessage, is_command: bool) -> bool {
    if msg.is_outgoing && !filter.outgoing {
        return false;
    }
    if !msg.is_outgoing && !filter.incoming {
        return false;
    }
    if filter.only_commands && !is_command {
        return false;
    }
    if !filter.chat_ids.is_empty() && !filter.chat_ids.contains(&msg.chat_id) {
        return false;
    }
    if let Some(pattern) = &filter.regex {
        let Ok(re) = Regex::new(pattern) else {
            return false;
        };
        if !re.is_match(&msg.text) {
            return false;
        }
    }
    true
}

// Keep unused import check clean if PagedListView is exported from lib/dispatcher.
#[allow(dead_code)]
fn _type_anchor(_: Option<PagedListView>) {}
