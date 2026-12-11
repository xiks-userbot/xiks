use async_trait::async_trait;
use xiks_core::{CoreError, HostBridge, ModuleDriver, Result};
use xiks_types::{
    ArgSpec, BuiltinAction, ButtonStyle, Capability, CapabilitySet, CardField, CardStatus,
    CardView, CommandInvocation, CommandSpec, LocalizedText, ModuleManifest, RichBuilder,
    SecurityLevel, UiButton, UiView,
};

pub struct CoreSecurityModule {
    manifest: ModuleManifest,
}

impl Default for CoreSecurityModule {
    fn default() -> Self {
        Self::new()
    }
}

impl CoreSecurityModule {
    pub fn new() -> Self {
        let mut m = ModuleManifest::new("core.security", "Security", env!("CARGO_PKG_VERSION"));
        m.author = "Xiks Core".into();
        m.category = "core".into();
        m.icon = Some("🛡️".into());
        m.description = LocalizedText::new("Owner, sudoers, and per-user command ACL rules")
            .with("ru", "Управление sudo-доступом и правами команд (sudoers)");
        m.capabilities = CapabilitySet::from_caps([
            Capability::InlineUi,
            Capability::TelegramRead,
            Capability::TelegramSend,
            Capability::TelegramMutate,
            Capability::HostControl,
        ]);
        m.commands = vec![
            CommandSpec::new(
                "sec",
                LocalizedText::new("Show current security ACL summary")
                    .with("ru", "Показать текущие права доступа"),
            ),
            CommandSpec::new(
                "sudo",
                LocalizedText::new(
                    "Manage sudo users and sudoers-style per-user command rules (add/del/allow/deny/revoke/rule/list)",
                )
                .with(
                    "ru",
                    "Управление sudo и точечными правами (add/del/allow/deny/revoke/rule/list)",
                ),
            )
            .with_usage(
                "[list | add|del <id|reply> | allow|deny|revoke <id> <cmd|mod...> | rule <scope> <level|remove>]",
            )
            .with_args([
                ArgSpec::optional(
                    "action",
                    LocalizedText::new("list|add|del|allow|deny|revoke|rule or user_id")
                        .with("ru", "Подкоманда (list|add|del|allow|deny|revoke|rule) или user_id"),
                ),
                ArgSpec::optional(
                    "target",
                    LocalizedText::new("Telegram user_id or rule scope key")
                        .with("ru", "ID пользователя Telegram или scope-ключ правила"),
                ),
                ArgSpec::optional(
                    "rest",
                    LocalizedText::new("Commands/modules or access level")
                        .with("ru", "Команды/модули или уровень (owner|sudo|public|disabled|remove)"),
                ),
            ]),
        ];
        Self { manifest: m }
    }

    fn build_summary_card(host: &HostBridge, title: &str) -> Result<UiView> {
        let sec = host.security_manager();
        let users = sec.list_users()?;
        let rules = sec.list_targeted_rules()?;
        let mut details = RichBuilder::new();
        if users.is_empty() && rules.is_empty() {
            details.italic("Дополнительные sudo и точечные правила не заданы.");
        } else {
            if !users.is_empty() {
                details.bold("Sudo-пользователи:").newline();
                for (uid, lvl, note) in &users {
                    details
                        .text("• ")
                        .code(&uid.to_string())
                        .text(" → ")
                        .bold(&level_label(*lvl));
                    if !note.is_empty() {
                        details.text(" (").text(note).text(")");
                    }
                    details.newline();
                }
            }
            if !rules.is_empty() {
                if !users.is_empty() {
                    details.newline();
                }
                details.bold("Точечные правила (sudoers):").newline();
                for (scope, lvl) in &rules {
                    details
                        .text("• ")
                        .code(scope)
                        .text(" → ")
                        .bold(&level_label(*lvl))
                        .newline();
                }
            }
        }
        let info = host.core_info();
        Ok(UiView::Card(CardView {
            title: title.into(),
            status: CardStatus::Info,
            description: None,
            fields: vec![
                CardField {
                    label: "Owner ID".into(),
                    value: info.owner_id.to_string(),
                    code: true,
                },
                CardField {
                    label: "UI Access".into(),
                    value: info.ui_access.as_str().into(),
                    code: true,
                },
                CardField {
                    label: "Command Access".into(),
                    value: info.command_access.as_str().into(),
                    code: true,
                },
                CardField {
                    label: "Sudoers".into(),
                    value: users.len().to_string(),
                    code: true,
                },
                CardField {
                    label: "Sudoers Rules".into(),
                    value: rules.len().to_string(),
                    code: true,
                },
            ],
            collapsible_details: Some(details.build()),
            rows: vec![
                vec![
                    UiButton::builtin(
                        "🎛️ Доступ к UI",
                        BuiltinAction::OpenConfig {
                            module_id: Some("core.config".into()),
                            key: Some("ui_access".into()),
                            page: 0,
                        },
                    )
                    .with_style(ButtonStyle::Primary),
                    UiButton::builtin(
                        "🗣️ Доступ к командам",
                        BuiltinAction::OpenConfig {
                            module_id: Some("core.config".into()),
                            key: Some("command_access".into()),
                            page: 0,
                        },
                    )
                    .with_style(ButtonStyle::Primary),
                ],
                vec![
                    UiButton::builtin(
                        "🧩 Команды",
                        BuiltinAction::OpenHelp {
                            module_id: Some("core.security".into()),
                            page: 0,
                        },
                    ),
                    UiButton::builtin("✖️ Закрыть", BuiltinAction::Close)
                        .with_style(ButtonStyle::Danger),
                ],
            ],
        }))
    }
}

#[async_trait]
impl ModuleDriver for CoreSecurityModule {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    async fn on_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        let sec = host.security_manager();
        match inv.command.as_str() {
            "sec" => {
                let card = Self::build_summary_card(host, "🛡️ Security & ACL")?;
                host.emit_view(inv, card).await?;
            }
            "sudo" => {
                let args = &inv.args;
                if args.is_empty() {
                    if let Some((uid, note)) = resolve_reply_user(host, inv).await? {
                        sec.set_user_level(uid, SecurityLevel::Sudo, &note)?;
                        answer_user_level(host, inv, uid, SecurityLevel::Sudo, &note).await?;
                    } else {
                        let card = Self::build_summary_card(host, "🪪 Sudoers")?;
                        host.emit_view(inv, card).await?;
                    }
                    return Ok(());
                }

                let sub = args[0].to_ascii_lowercase();
                match sub.as_str() {
                    "list" | "ls" | "show" => {
                        let card = Self::build_summary_card(host, "🪪 Sudoers")?;
                        host.emit_view(inv, card).await?;
                    }
                    "add" | "+" | "grant" => {
                        let (uid, note, consumed) =
                            resolve_target_user(host, inv, &args[1..]).await?;
                        let level = match args.get(1 + consumed) {
                            Some(raw) => parse_level(raw)?,
                            None => SecurityLevel::Sudo,
                        };
                        sec.set_user_level(uid, level, &note)?;
                        answer_user_level(host, inv, uid, level, &note).await?;
                    }
                    "del" | "rm" | "remove" | "delete" | "-" => {
                        let (uid, _note, _) = resolve_target_user(host, inv, &args[1..]).await?;
                        let removed = sec.remove_user_level(uid)?;
                        let text = if removed {
                            format!("🗑️ Пользователь {uid} удалён из sudoers.")
                        } else {
                            format!("ℹ️ Пользователь {uid} не был в sudoers.")
                        };
                        host.telegram_answer(
                            &inv.message,
                            &RichBuilder::new().text(&text).build(),
                            Default::default(),
                        )
                        .await?;
                    }
                    "allow" | "deny" | "revoke" | "unallow" | "undeny" | "reset" => {
                        let (uid, _note, consumed) =
                            resolve_target_user(host, inv, &args[1..]).await?;
                        let raw_targets = &args[1 + consumed..];
                        if raw_targets.is_empty() {
                            return Err(usage_err(format!(
                                "использование: .sudo {sub} <user_id|reply> <команда_или_модуль...>"
                            )));
                        }
                        let prefixes = host.core_info().prefixes;
                        let keys: Vec<String> = raw_targets
                            .iter()
                            .map(|t| user_scoped_key(t, uid, &prefixes))
                            .collect();

                        if matches!(sub.as_str(), "revoke" | "unallow" | "undeny" | "reset") {
                            for k in &keys {
                                let _ = sec.delete_targeted_rule(k)?;
                            }
                            let mut rb = RichBuilder::new();
                            rb.text("🗑️ Удалены правила для ")
                                .code(&uid.to_string())
                                .text(": ");
                            append_code_list(&mut rb, &keys);
                            host.telegram_answer(&inv.message, &rb.build(), Default::default())
                                .await?;
                        } else {
                            let lvl = if sub == "allow" {
                                SecurityLevel::Public
                            } else {
                                SecurityLevel::Disabled
                            };
                            for k in &keys {
                                sec.set_targeted_rule(k, lvl)?;
                            }
                            let mut rb = RichBuilder::new();
                            if sub == "allow" {
                                rb.text("✅ Пользователю ")
                                    .code(&uid.to_string())
                                    .text(" разрешено: ");
                            } else {
                                rb.text("⛔ Пользователю ")
                                    .code(&uid.to_string())
                                    .text(" запрещено: ");
                            }
                            append_code_list(&mut rb, &keys);
                            host.telegram_answer(&inv.message, &rb.build(), Default::default())
                                .await?;
                        }
                    }
                    "rule" | "tsec" | "acl" | "set" => {
                        let prefixes = host.core_info().prefixes;
                        if args.len() >= 3
                            && matches!(
                                args[1].to_ascii_lowercase().as_str(),
                                "del" | "rm" | "remove"
                            )
                        {
                            let scope = normalize_scope_key(&args[2], &prefixes);
                            sec.delete_targeted_rule(&scope)?;
                            host.telegram_answer(
                                &inv.message,
                                &RichBuilder::new()
                                    .text("🗑️ Правило удалено: ")
                                    .code(&scope)
                                    .build(),
                                Default::default(),
                            )
                            .await?;
                            return Ok(());
                        }
                        let raw_scope = args.get(1).ok_or_else(|| {
                            usage_err(
                                "использование: .sudo rule <scope_key> <owner|sudo|public|disabled|remove>",
                            )
                        })?;
                        let lvl_str = args.get(2).ok_or_else(|| {
                            usage_err("укажите уровень (owner|sudo|public|disabled) или remove")
                        })?;
                        let scope = normalize_scope_key(raw_scope, &prefixes);
                        if matches!(
                            lvl_str.to_ascii_lowercase().as_str(),
                            "remove" | "del" | "rm"
                        ) {
                            sec.delete_targeted_rule(&scope)?;
                            host.telegram_answer(
                                &inv.message,
                                &RichBuilder::new()
                                    .text("🗑️ Правило удалено: ")
                                    .code(&scope)
                                    .build(),
                                Default::default(),
                            )
                            .await?;
                        } else {
                            let lvl = parse_level(lvl_str)?;
                            sec.set_targeted_rule(&scope, lvl)?;
                            host.telegram_answer(
                                &inv.message,
                                &RichBuilder::new()
                                    .text("✅ Правило ")
                                    .code(&scope)
                                    .text(" → ")
                                    .bold(&level_label(lvl))
                                    .build(),
                                Default::default(),
                            )
                            .await?;
                        }
                    }
                    _ => {
                        // Shorthand: `.sudo <user_id> [sudo|owner|public|remove]`
                        let uid: i64 = args[0].parse().map_err(|_| {
                            usage_err(
                                "использование: .sudo [list | add|del <id|reply> | allow|deny|revoke <id> <cmd...> | rule <scope> <level|remove>]",
                            )
                        })?;
                        let action = args
                            .get(1)
                            .map(|s| s.to_ascii_lowercase())
                            .unwrap_or_else(|| "sudo".into());
                        if matches!(action.as_str(), "remove" | "del" | "rm") {
                            sec.remove_user_level(uid)?;
                            let rich = RichBuilder::new()
                                .text("🗑️ Права пользователя ")
                                .code(&uid.to_string())
                                .text(" сброшены.")
                                .build();
                            host.telegram_answer(&inv.message, &rich, Default::default())
                                .await?;
                        } else {
                            let level = parse_level(&action)?;
                            sec.set_user_level(uid, level, "")?;
                            answer_user_level(host, inv, uid, level, "").await?;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn append_code_list(rb: &mut RichBuilder, items: &[String]) {
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            rb.text(", ");
        }
        rb.code(item);
    }
}

async fn resolve_reply_user(
    host: &HostBridge,
    inv: &CommandInvocation,
) -> Result<Option<(i64, String)>> {
    let Some(reply_id) = inv.message.reply_to_msg_id else {
        return Ok(None);
    };
    let fetched = host
        .telegram_get_messages(inv.message.chat_id, &[reply_id])
        .await?;
    if let Some(Some(replied)) = fetched.into_iter().next()
        && let Some(uid) = replied.sender_id
    {
        let note = replied.sender_name.unwrap_or_default();
        return Ok(Some((uid, note)));
    }
    Ok(None)
}

async fn resolve_target_user(
    host: &HostBridge,
    inv: &CommandInvocation,
    rest: &[String],
) -> Result<(i64, String, usize)> {
    if let Some(first) = rest.first()
        && let Ok(uid) = first.parse::<i64>()
    {
        return Ok((uid, String::new(), 1));
    }
    if let Some((uid, note)) = resolve_reply_user(host, inv).await? {
        return Ok((uid, note, 0));
    }
    Err(usage_err(
        "укажите числовой user_id или отправьте команду реплаем на сообщение пользователя",
    ))
}

async fn answer_user_level(
    host: &HostBridge,
    inv: &CommandInvocation,
    uid: i64,
    level: SecurityLevel,
    note: &str,
) -> Result<()> {
    let mut rb = RichBuilder::new();
    rb.text("✅ Для ").code(&uid.to_string());
    if !note.is_empty() {
        rb.text(" (").text(note).text(")");
    }
    rb.text(" установлен уровень ").bold(&level_label(level));
    host.telegram_answer(&inv.message, &rb.build(), Default::default())
        .await?;
    Ok(())
}

fn strip_leading_prefix<'a>(raw: &'a str, prefixes: &[String]) -> &'a str {
    let trimmed = raw.trim();
    for p in prefixes {
        if let Some(rest) = trimmed.strip_prefix(p.as_str()) {
            return rest.trim();
        }
    }
    trimmed.trim_start_matches(['.', '>', '!', '/'])
}

fn normalize_scope_key(raw: &str, prefixes: &[String]) -> String {
    let clean = strip_leading_prefix(raw, prefixes);
    if clean.starts_with("cmd:") || clean.starts_with("mod:") {
        return clean.to_ascii_lowercase();
    }
    let (base, suffix) = match clean.split_once('@') {
        Some((b, s)) => (b, Some(s)),
        None => (clean, None),
    };
    let kind_prefixed = if base.contains('.') {
        format!("mod:{}", base.to_ascii_lowercase())
    } else {
        format!("cmd:{}", base.to_ascii_lowercase())
    };
    match suffix {
        Some(s) => format!("{kind_prefixed}@{}", s.to_ascii_lowercase()),
        None => kind_prefixed,
    }
}

fn user_scoped_key(raw: &str, uid: i64, prefixes: &[String]) -> String {
    let base = normalize_scope_key(raw, prefixes);
    if base.contains(":user:") || base.contains("@user:") {
        base
    } else if base.contains("@chat:") {
        format!("{base}:user:{uid}")
    } else {
        format!("{base}@user:{uid}")
    }
}

fn level_label(level: SecurityLevel) -> String {
    match level {
        SecurityLevel::Owner => "owner".into(),
        SecurityLevel::Sudo => "sudo".into(),
        SecurityLevel::Public => "public".into(),
        SecurityLevel::Disabled => "disabled".into(),
    }
}

fn usage_err(msg: impl Into<String>) -> CoreError {
    CoreError::Plugin {
        module_id: "core.security".into(),
        message: msg.into(),
    }
}

fn parse_level(s: &str) -> Result<SecurityLevel> {
    match s.trim().to_ascii_lowercase().as_str() {
        "owner" => Ok(SecurityLevel::Owner),
        "sudo" | "support" | "trusted" => Ok(SecurityLevel::Sudo),
        "public" | "all" => Ok(SecurityLevel::Public),
        "disabled" | "off" | "deny" => Ok(SecurityLevel::Disabled),
        other => Err(usage_err(format!(
            "неизвестный уровень '{other}' (доступны: owner, sudo, public, disabled)"
        ))),
    }
}
