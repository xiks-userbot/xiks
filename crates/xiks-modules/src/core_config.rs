use async_trait::async_trait;
use std::time::Instant;
use xiks_core::{CoreError, HostBridge, ModuleDriver, PendingPrompt, PendingPromptKind, Result};
use xiks_types::{
    ArgSpec, BuiltinAction, ButtonStyle, CallbackEvent, Capability, CapabilitySet, CardField,
    CardStatus, CardView, CommandAccessPolicy, CommandInvocation, CommandSpec, ConfigField,
    ConfigSchema, ConfigValue, FormView, ListEntry, LocalizedText, ModuleManifest, PagedListView,
    RichBuilder, ThemeSpec, UiAccessPolicy, UiButton, UiView, Validator,
};

pub struct CoreConfigModule {
    manifest: ModuleManifest,
}

impl Default for CoreConfigModule {
    fn default() -> Self {
        Self::new()
    }
}

impl CoreConfigModule {
    pub fn new() -> Self {
        let mut m = ModuleManifest::new("core.config", "Config Studio", env!("CARGO_PKG_VERSION"));
        m.author = "Xiks Core".into();
        m.category = "core".into();
        m.icon = Some("⚙️".into());
        m.description =
            LocalizedText::new("Interactive config editor, themes, prefixes, and language").with(
                "ru",
                "Интерактивный редактор настроек, тем оформления, префиксов и языка",
            );
        m.capabilities = CapabilitySet::from_caps([
            Capability::Storage,
            Capability::InlineUi,
            Capability::TelegramSend,
            Capability::TelegramMutate,
            Capability::HostControl,
        ]);
        m.commands = vec![
            CommandSpec::new(
                "cfg",
                LocalizedText::new("Open interactive module config studio")
                    .with("ru", "Открыть интерактивный редактор настроек модулей"),
            )
            .with_aliases(["config", "set"])
            .with_usage("[module] [key] [value]")
            .with_args([
                ArgSpec::optional(
                    "module",
                    LocalizedText::new("Module ID or name").with("ru", "ID или имя модуля"),
                ),
                ArgSpec::optional(
                    "key",
                    LocalizedText::new("Config key").with("ru", "Ключ настройки"),
                ),
                ArgSpec::optional(
                    "value",
                    LocalizedText::new("New value or ?").with("ru", "Новое значение"),
                ),
            ]),
            CommandSpec::new(
                "theme",
                LocalizedText::new("Switch or preview UI theme")
                    .with("ru", "Переключить или посмотреть темы оформления"),
            )
            .with_usage("[aurora|cyberpunk|minimal|hikka]")
            .with_args([ArgSpec::optional(
                "theme_id",
                LocalizedText::new("Theme preset identifier").with("ru", "ID темы оформления"),
            )]),
            CommandSpec::new(
                "prefix",
                LocalizedText::new("View or change command prefixes (add/del/reset)").with(
                    "ru",
                    "Показать или изменить префиксы команд (add/del/reset)",
                ),
            )
            .with_aliases(["prefixes"])
            .with_usage("[add|del|reset | p1 p2...]")
            .with_args([ArgSpec::optional(
                "action_or_prefixes",
                LocalizedText::new("Subcommand (add/del/reset) or prefix list")
                    .with("ru", "Подкоманда (add/del/reset) или список префиксов"),
            )]),
            CommandSpec::new(
                "lang",
                LocalizedText::new("Set interface language (ru / en)")
                    .with("ru", "Выбрать язык интерфейса (ru / en)"),
            )
            .with_usage("[ru|en]")
            .with_args([ArgSpec::optional(
                "language",
                LocalizedText::new("Language code (ru / en)").with("ru", "Код языка (ru / en)"),
            )]),
        ];
        m.config_schema = ConfigSchema::new(vec![
            ConfigField::new(
                "prefixes",
                ConfigValue::String(".".into()),
                LocalizedText::new("Command prefixes separated by space (e.g. \". !\")")
                    .with("ru", "Префиксы команд через пробел (например \". !\")"),
            )
            .with_validator(Validator::Regex {
                pattern: r"\S+".into(),
            }),
            ConfigField::new(
                "theme",
                ConfigValue::String("aurora".into()),
                LocalizedText::new("Active UI visual theme").with("ru", "Активная тема оформления"),
            )
            .with_validator(Validator::Choice {
                options: ThemeSpec::presets().into_iter().map(|t| t.id).collect(),
            }),
            ConfigField::new(
                "language",
                ConfigValue::String("ru".into()),
                LocalizedText::new("Interface language").with("ru", "Язык интерфейса"),
            )
            .with_validator(Validator::Choice {
                options: vec!["ru".into(), "en".into()],
            }),
            ConfigField::new(
                "ui_access",
                ConfigValue::String(UiAccessPolicy::default().as_str().into()),
                LocalizedText::new("Who can interact with UI buttons (owner|caller|sudo|public)")
                    .with(
                        "ru",
                        "Кто может нажимать кнопки интерактивного UI (owner|caller|sudo|public)",
                    ),
            )
            .with_validator(Validator::Choice {
                options: UiAccessPolicy::options(),
            }),
            ConfigField::new(
                "command_access",
                ConfigValue::String(CommandAccessPolicy::default().as_str().into()),
                LocalizedText::new(
                    "Who besides the owner can invoke bot commands (owner|sudo|public)",
                )
                .with(
                    "ru",
                    "На чьи команды помимо владельца реагирует бот (owner|sudo|public)",
                ),
            )
            .with_validator(Validator::Choice {
                options: CommandAccessPolicy::options(),
            }),
            ConfigField::new(
                "auto_clean_ui",
                ConfigValue::Bool(true),
                LocalizedText::new(
                    "Auto-delete the previous companion inline menu in the same chat when opening a new one",
                )
                .with(
                    "ru",
                    "Авто-удалять предыдущее inline-меню компаньона в этом чате при открытии нового",
                ),
            )
            .with_validator(Validator::Boolean),
        ]);
        Self { manifest: m }
    }

    fn build_modules_picker(host: &HostBridge, page: u32) -> Result<UiView> {
        let reg = host.registry()?;
        let modules = reg.list_modules();
        let mut items = Vec::new();
        for summary in modules {
            let fields = summary.manifest.config_schema.fields.len();
            if fields == 0 {
                continue;
            }
            let icon = summary.manifest.icon.as_deref().unwrap_or("⚙️");
            items.push(ListEntry {
                title: summary.manifest.name.clone(),
                subtitle: Some(format!("{fields} настроек")),
                badge: Some(icon.to_string()),
                button: Some(UiButton::builtin(
                    format!("{icon} {}", summary.manifest.name),
                    BuiltinAction::OpenConfig {
                        module_id: Some(summary.manifest.id.clone()),
                        key: None,
                        page: 0,
                    },
                )),
            });
        }

        let info = host.core_info();
        let mut header = RichBuilder::new();
        header
            .text("Тема: ")
            .code(&info.theme_id)
            .text("  •  Язык: ")
            .code(&info.language)
            .text("  •  Префиксы: ")
            .code(&info.prefixes.join(" "));

        Ok(UiView::PagedList(PagedListView {
            title: "⚙️ Config Studio".into(),
            header: Some(header.build()),
            items,
            page,
            per_page: 8,
            extra_rows: vec![vec![
                UiButton::builtin(
                    "🎨 Выбрать тему",
                    BuiltinAction::SetTheme {
                        theme_id: "__menu__".into(),
                    },
                )
                .with_style(ButtonStyle::Primary),
                UiButton::builtin(
                    "🧩 Список модулей",
                    BuiltinAction::OpenHelp {
                        module_id: None,
                        page: 0,
                    },
                ),
            ]],
            columns: 2,
        }))
    }

    fn build_module_fields(host: &HostBridge, module_id: &str, page: u32) -> Result<UiView> {
        let entries = host.config_manager().entries(module_id)?;
        let lang = host.core_info().language;

        let items = entries
            .into_iter()
            .map(|(field, val)| {
                let preview = val.display_compact(field.secret);
                ListEntry {
                    title: field.key.clone(),
                    subtitle: Some(format!("{preview} — {}", field.description.resolve(&lang))),
                    badge: Some(if field.secret { "🔐" } else { "🔧" }.into()),
                    button: Some(UiButton::builtin(
                        format!("🔧 {}", field.key),
                        BuiltinAction::OpenConfig {
                            module_id: Some(module_id.to_string()),
                            key: Some(field.key),
                            page: 0,
                        },
                    )),
                }
            })
            .collect();

        Ok(UiView::PagedList(PagedListView {
            title: format!("⚙️ Настройки • {module_id}"),
            header: None,
            items,
            page,
            per_page: 8,
            extra_rows: vec![
                vec![UiButton::builtin(
                    "⚙️ Главное меню Config Studio",
                    BuiltinAction::OpenConfig {
                        module_id: None,
                        key: None,
                        page: 0,
                    },
                )],
                vec![
                    UiButton::builtin(
                        "◀️ К модулю",
                        BuiltinAction::OpenHelp {
                            module_id: Some(module_id.to_string()),
                            page: 0,
                        },
                    ),
                    UiButton::builtin(
                        "🧩 Список модулей",
                        BuiltinAction::OpenHelp {
                            module_id: None,
                            page: 0,
                        },
                    ),
                ],
            ],
            columns: 2,
        }))
    }

    fn build_field_editor(host: &HostBridge, module_id: &str, key: &str) -> Result<UiView> {
        let entries = host.config_manager().entries(module_id)?;
        let (field, value) = entries
            .into_iter()
            .find(|(f, _)| f.key == key)
            .ok_or_else(|| CoreError::UnknownConfigKey {
                module_id: module_id.to_string(),
                key: key.to_string(),
            })?;
        let lang = host.core_info().language;

        let mut rb = RichBuilder::new();
        rb.italic(field.description.resolve(&lang))
            .newline()
            .newline()
            .kv("Текущее", &value.display_compact(field.secret))
            .kv("По умолчанию", &field.default.display_compact(field.secret))
            .kv("Тип", value.kind_name());

        let mut rows = build_editor_controls(module_id, &field, &value);
        rows.push(vec![
            UiButton::builtin(
                "♻️ Сброс",
                BuiltinAction::ResetConfig {
                    module_id: module_id.to_string(),
                    key: key.to_string(),
                },
            ),
            UiButton::builtin(
                "◀️ Настройки модуля",
                BuiltinAction::OpenConfig {
                    module_id: Some(module_id.to_string()),
                    key: None,
                    page: 0,
                },
            ),
        ]);
        rows.push(vec![
            UiButton::builtin(
                "⚙️ Config Studio",
                BuiltinAction::OpenConfig {
                    module_id: None,
                    key: None,
                    page: 0,
                },
            ),
            UiButton::builtin(
                "🧩 Список модулей",
                BuiltinAction::OpenHelp {
                    module_id: None,
                    page: 0,
                },
            ),
            UiButton::builtin("✖️ Закрыть", BuiltinAction::Close).with_style(ButtonStyle::Danger),
        ]);

        Ok(UiView::Form(FormView {
            title: format!("🔧 {module_id} • {key}"),
            subtitle: None,
            body: rb.build(),
            rows,
            footer: None,
        }))
    }

    fn build_theme_picker(host: &HostBridge) -> UiView {
        let active = host.core_info().theme_id;
        let presets = ThemeSpec::presets();
        let mut rb = RichBuilder::new();
        rb.text("Выберите визуальную тему для карточек, меню и списков команд:")
            .newline()
            .newline();

        let mut btn_row = Vec::new();
        let mut rows = Vec::new();
        for theme in presets {
            let marker = if theme.id == active { "✅ " } else { "" };
            rb.text(&theme.bullet)
                .text(" ")
                .bold(&format!("{marker}{}", theme.name))
                .text(" (")
                .code(&theme.id)
                .text(") — ")
                .italic(&theme.description)
                .newline();

            btn_row.push(
                UiButton::builtin(
                    format!("{marker}{}", theme.name),
                    BuiltinAction::SetTheme {
                        theme_id: theme.id.clone(),
                    },
                )
                .with_style(if theme.id == active {
                    ButtonStyle::Success
                } else {
                    ButtonStyle::Default
                }),
            );
            if btn_row.len() >= 2 {
                rows.push(std::mem::take(&mut btn_row));
            }
        }
        if !btn_row.is_empty() {
            rows.push(btn_row);
        }
        rows.push(vec![
            UiButton::builtin(
                "◀️ В настройки",
                BuiltinAction::OpenConfig {
                    module_id: None,
                    key: None,
                    page: 0,
                },
            ),
            UiButton::builtin("✖️ Закрыть", BuiltinAction::Close).with_style(ButtonStyle::Danger),
        ]);

        UiView::Form(FormView {
            title: "🎨 Темы оформления Xiks".into(),
            subtitle: Some(format!("Активна: {active}")),
            body: rb.build(),
            rows,
            footer: None,
        })
    }

    fn resolve_module_id(host: &HostBridge, query: &str) -> Result<String> {
        let reg = host.registry()?;
        let modules = reg.list_modules();
        let q = query.trim();
        modules
            .iter()
            .find(|m| {
                m.manifest.id.eq_ignore_ascii_case(q)
                    || m.manifest.name.eq_ignore_ascii_case(q)
                    || m.manifest.id.eq_ignore_ascii_case(&format!("core.{q}"))
                    || (q.eq_ignore_ascii_case("core") && m.manifest.id == "core.config")
            })
            .map(|m| m.manifest.id.clone())
            .ok_or_else(|| CoreError::UnknownModule(query.to_string()))
    }

    fn apply_prefixes(host: &HostBridge, raw_items: Vec<String>) -> Result<Vec<String>> {
        let normalized = normalize_prefixes(raw_items)?;
        let joined = normalized.join(" ");
        host.config_manager()
            .update_core_info(|c| c.prefixes = normalized.clone())?;
        host.config_manager()
            .set("core.config", "prefixes", ConfigValue::String(joined))?;
        let json = serde_json::to_string(&normalized)?;
        host.storage_set_raw("prefixes", &json)?;
        Ok(normalized)
    }

    fn apply_theme(host: &HostBridge, theme_id: &str) -> Result<ThemeSpec> {
        let theme = ThemeSpec::by_id(theme_id).ok_or_else(|| {
            CoreError::Ui(format!(
                "неизвестная тема '{theme_id}'. Доступны: aurora, cyberpunk, minimal, hikka"
            ))
        })?;
        host.config_manager()
            .update_core_info(|c| c.theme_id = theme.id.clone())?;
        host.config_manager().set(
            "core.config",
            "theme",
            ConfigValue::String(theme.id.clone()),
        )?;
        Ok(theme)
    }

    fn apply_language(host: &HostBridge, lang: &str) -> Result<String> {
        let norm = lang.trim().to_lowercase();
        host.config_manager()
            .set("core.config", "language", ConfigValue::String(norm.clone()))?;
        host.config_manager()
            .update_core_info(|c| c.language = norm.clone())?;
        Ok(norm)
    }
}

fn parse_prefixes_text(raw: &str) -> Result<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[')
        && let Ok(list) = serde_json::from_str::<Vec<String>>(trimmed)
    {
        return normalize_prefixes(list);
    }
    let parts = trimmed
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>();
    normalize_prefixes(parts)
}

fn normalize_prefixes(items: Vec<String>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for item in items {
        let p = item.trim().to_string();
        if !p.is_empty() && !out.contains(&p) {
            out.push(p);
        }
    }
    if out.is_empty() {
        return Err(CoreError::Ui(
            "список префиксов не может быть пустым (пример: . ! ?)".into(),
        ));
    }
    Ok(out)
}

fn build_editor_controls(
    module_id: &str,
    field: &ConfigField,
    value: &ConfigValue,
) -> Vec<Vec<UiButton>> {
    let mut rows = Vec::new();
    match &field.validator {
        Validator::Boolean => {
            let current = value.as_bool().unwrap_or(false);
            let label = if current {
                "✅ Включено (нажмите, чтобы выключить)"
            } else {
                "❌ Выключено (нажмите, чтобы включить)"
            };
            rows.push(vec![
                UiButton::builtin(
                    label,
                    BuiltinAction::ToggleConfig {
                        module_id: module_id.to_string(),
                        key: field.key.clone(),
                    },
                )
                .with_style(if current {
                    ButtonStyle::Success
                } else {
                    ButtonStyle::Primary
                }),
            ]);
        }
        Validator::Choice { options } => {
            let active = value.as_str().unwrap_or("");
            let mut row = Vec::new();
            for (idx, opt) in options.iter().enumerate() {
                let prefix = if opt == active { "• " } else { "" };
                row.push(UiButton::builtin(
                    format!("{prefix}{opt}"),
                    BuiltinAction::SelectChoice {
                        module_id: module_id.to_string(),
                        key: field.key.clone(),
                        index: idx,
                    },
                ));
                if row.len() >= 3 {
                    rows.push(std::mem::take(&mut row));
                }
            }
            if !row.is_empty() {
                rows.push(row);
            }
        }
        Validator::Integer { .. } | Validator::Float { .. } => {
            rows.push(vec![
                UiButton::builtin(
                    "-10",
                    BuiltinAction::StepConfig {
                        module_id: module_id.to_string(),
                        key: field.key.clone(),
                        delta: -10.0,
                    },
                ),
                UiButton::builtin(
                    "-1",
                    BuiltinAction::StepConfig {
                        module_id: module_id.to_string(),
                        key: field.key.clone(),
                        delta: -1.0,
                    },
                ),
                UiButton::builtin(
                    "+1",
                    BuiltinAction::StepConfig {
                        module_id: module_id.to_string(),
                        key: field.key.clone(),
                        delta: 1.0,
                    },
                ),
                UiButton::builtin(
                    "+10",
                    BuiltinAction::StepConfig {
                        module_id: module_id.to_string(),
                        key: field.key.clone(),
                        delta: 10.0,
                    },
                ),
            ]);
            rows.push(vec![
                UiButton::builtin(
                    "✏️ Ввести в чате",
                    BuiltinAction::PromptConfig {
                        module_id: module_id.to_string(),
                        key: field.key.clone(),
                    },
                )
                .with_style(ButtonStyle::Primary),
            ]);
        }
        _ => {
            rows.push(vec![
                UiButton::builtin(
                    "✏️ Изменить значение",
                    BuiltinAction::PromptConfig {
                        module_id: module_id.to_string(),
                        key: field.key.clone(),
                    },
                )
                .with_style(ButtonStyle::Primary),
            ]);
        }
    }
    rows
}

#[async_trait]
impl ModuleDriver for CoreConfigModule {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    async fn on_load(&self, host: &HostBridge) -> Result<()> {
        let info = host.core_info();
        if let Some(raw_kv) = host.storage_get_raw("prefixes")?
            && let Ok(saved_prefixes) = serde_json::from_str::<Vec<String>>(&raw_kv)
            && !saved_prefixes.is_empty()
            && saved_prefixes != info.prefixes
        {
            host.config_manager()
                .update_core_info(|c| c.prefixes = saved_prefixes.clone())?;
        }
        let latest = host.core_info();
        let _ = host.config_manager().set(
            "core.config",
            "prefixes",
            ConfigValue::String(latest.prefixes.join(" ")),
        );
        let _ =
            host.config_manager()
                .set("core.config", "theme", ConfigValue::String(latest.theme_id));
        let _ = host.config_manager().set(
            "core.config",
            "language",
            ConfigValue::String(latest.language),
        );
        let _ = host.config_manager().set(
            "core.config",
            "ui_access",
            ConfigValue::String(latest.ui_access.as_str().into()),
        );
        let _ = host.config_manager().set(
            "core.config",
            "command_access",
            ConfigValue::String(latest.command_access.as_str().into()),
        );
        let _ = host.config_manager().set(
            "core.config",
            "auto_clean_ui",
            ConfigValue::Bool(latest.auto_clean_ui),
        );
        Ok(())
    }

    async fn on_config_changed(
        &self,
        host: &HostBridge,
        key: &str,
        value: &ConfigValue,
    ) -> Result<()> {
        match key {
            "prefixes" => {
                let raw = value.as_str().unwrap_or(".");
                let parsed = parse_prefixes_text(raw)?;
                let joined = parsed.join(" ");
                host.config_manager()
                    .update_core_info(|c| c.prefixes = parsed.clone())?;
                host.storage_set_raw("prefixes", &serde_json::to_string(&parsed)?)?;
                if raw != joined {
                    // Keep stored text normalized cleanly.
                    let _ = host.config_manager().set(
                        "core.config",
                        "prefixes",
                        ConfigValue::String(joined),
                    );
                }
            }
            "theme" => {
                if let Some(id) = value.as_str()
                    && let Some(theme) = ThemeSpec::by_id(id)
                {
                    host.config_manager()
                        .update_core_info(|c| c.theme_id = theme.id)?;
                }
            }
            "language" => {
                if let Some(lang) = value.as_str() {
                    let norm = lang.trim().to_lowercase();
                    host.config_manager()
                        .update_core_info(|c| c.language = norm)?;
                }
            }
            "ui_access" => {
                if let Some(raw) = value.as_str()
                    && let Some(policy) = UiAccessPolicy::parse(raw)
                {
                    host.config_manager()
                        .update_core_info(|c| c.ui_access = policy)?;
                }
            }
            "command_access" => {
                if let Some(raw) = value.as_str()
                    && let Some(policy) = CommandAccessPolicy::parse(raw)
                {
                    host.config_manager()
                        .update_core_info(|c| c.command_access = policy)?;
                }
            }
            "auto_clean_ui" => {
                if let Some(enabled) = value.as_bool() {
                    host.config_manager()
                        .update_core_info(|c| c.auto_clean_ui = enabled)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn on_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        match inv.command.as_str() {
            "theme" => {
                if let Some(target) = inv.args.first() {
                    Self::apply_theme(host, target)?;
                }
                let view = Self::build_theme_picker(host);
                host.emit_view(inv, view).await?;
            }
            "prefix" => {
                let mut current = host.core_info().prefixes;
                let active_prefix = current.first().map(String::as_str).unwrap_or(".");
                if inv.args.is_empty() {
                    let details = RichBuilder::new()
                        .text("Быстрое управление:")
                        .newline()
                        .text("  • ")
                        .code(&format!("{active_prefix}prefix <p1> [p2...]"))
                        .newline()
                        .text("  • ")
                        .code(&format!("{active_prefix}prefix add <p>"))
                        .newline()
                        .text("  • ")
                        .code(&format!("{active_prefix}prefix del <p>"))
                        .newline()
                        .text("  • ")
                        .code(&format!("{active_prefix}prefix reset"))
                        .build();
                    let card = UiView::Card(CardView {
                        title: "⌨️ Префиксы команд".into(),
                        status: CardStatus::Config,
                        description: None,
                        fields: vec![CardField {
                            label: "Активные".into(),
                            value: current.join(" "),
                            code: true,
                        }],
                        collapsible_details: Some(details),
                        rows: vec![vec![
                            UiButton::builtin(
                                "✏️ Изменить (.cfg)",
                                BuiltinAction::OpenConfig {
                                    module_id: Some("core.config".into()),
                                    key: Some("prefixes".into()),
                                    page: 0,
                                },
                            )
                            .with_style(ButtonStyle::Primary),
                            UiButton::builtin("✖️ Закрыть", BuiltinAction::Close)
                                .with_style(ButtonStyle::Danger),
                        ]],
                    });
                    host.emit_view(inv, card).await?;
                    return Ok(());
                }

                let next = match inv.args.first().map(|s| s.to_lowercase()).as_deref() {
                    Some("reset") if inv.args.len() == 1 => vec![".".into()],
                    Some("add") => {
                        if inv.args.len() < 2 {
                            return Err(CoreError::Ui(format!(
                                "укажите префикс: {active_prefix}prefix add !"
                            )));
                        }
                        current.extend(inv.args[1..].iter().cloned());
                        current
                    }
                    Some("del") | Some("remove") => {
                        if inv.args.len() < 2 {
                            return Err(CoreError::Ui(format!(
                                "укажите префикс: {active_prefix}prefix del !"
                            )));
                        }
                        let to_remove: Vec<String> =
                            inv.args[1..].iter().map(|s| s.trim().to_string()).collect();
                        current.retain(|p| !to_remove.contains(p));
                        if current.is_empty() {
                            return Err(CoreError::Ui(
                                "нельзя удалить последний оставшийся префикс".into(),
                            ));
                        }
                        current
                    }
                    _ => inv.args.clone(),
                };

                let saved = Self::apply_prefixes(host, next)?;
                let rich = RichBuilder::new()
                    .text("✅ Префиксы обновлены: ")
                    .code(&saved.join(" "))
                    .build();
                host.telegram_answer(&inv.message, &rich, Default::default())
                    .await?;
            }
            "lang" => {
                let Some(lang) = inv.args.first() else {
                    let current = host.core_info().language;
                    let card = UiView::Card(CardView {
                        title: "🌐 Язык интерфейса".into(),
                        status: CardStatus::Config,
                        description: None,
                        fields: vec![CardField {
                            label: "Текущий".into(),
                            value: current,
                            code: true,
                        }],
                        collapsible_details: None,
                        rows: vec![vec![
                            UiButton::builtin(
                                "🔧 Настроить",
                                BuiltinAction::OpenConfig {
                                    module_id: Some("core.config".into()),
                                    key: Some("language".into()),
                                    page: 0,
                                },
                            )
                            .with_style(ButtonStyle::Primary),
                            UiButton::builtin("✖️ Закрыть", BuiltinAction::Close)
                                .with_style(ButtonStyle::Danger),
                        ]],
                    });
                    host.emit_view(inv, card).await?;
                    return Ok(());
                };
                let norm = Self::apply_language(host, lang)?;
                let rich = RichBuilder::new()
                    .text("✅ Язык интерфейса: ")
                    .code(&norm)
                    .build();
                host.telegram_answer(&inv.message, &rich, Default::default())
                    .await?;
            }
            "cfg" => {
                if inv.args.len() >= 3 {
                    let mid = Self::resolve_module_id(host, &inv.args[0])?;
                    let key = &inv.args[1];
                    let raw_val = inv.args[2..].join(" ");
                    let new_val = host.config_manager().set_from_text(&mid, key, &raw_val)?;
                    host.registry()?
                        .notify_config_changed(&mid, key, &new_val)
                        .await?;
                    let view = Self::build_field_editor(host, &mid, key)?;
                    host.emit_view(inv, view).await?;
                    return Ok(());
                }
                let view = match inv.args.as_slice() {
                    [] => Self::build_modules_picker(host, 0)?,
                    [mod_q] => {
                        let mid = Self::resolve_module_id(host, mod_q)?;
                        Self::build_module_fields(host, &mid, 0)?
                    }
                    [mod_q, key] => {
                        let mid = Self::resolve_module_id(host, mod_q)?;
                        Self::build_field_editor(host, &mid, key)?
                    }
                    _ => unreachable!(),
                };
                host.emit_view(inv, view).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn on_callback(&self, host: &HostBridge, cb: &CallbackEvent) -> Result<()> {
        let action: BuiltinAction = serde_json::from_str(&cb.payload)?;
        let reg = host.registry()?;

        let (next_view, toast): (Option<UiView>, Option<String>) = match action {
            BuiltinAction::OpenConfig {
                module_id: None,
                page,
                ..
            } => (Some(Self::build_modules_picker(host, page)?), None),
            BuiltinAction::OpenConfig {
                module_id: Some(mid),
                key: None,
                page,
            } => (Some(Self::build_module_fields(host, &mid, page)?), None),
            BuiltinAction::OpenConfig {
                module_id: Some(mid),
                key: Some(key),
                ..
            } => (Some(Self::build_field_editor(host, &mid, &key)?), None),
            BuiltinAction::ToggleConfig { module_id, key } => {
                let cur = host
                    .config_manager()
                    .get(&module_id, &key)?
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let next_val = ConfigValue::Bool(!cur);
                let saved = host.config_manager().set(&module_id, &key, next_val)?;
                reg.notify_config_changed(&module_id, &key, &saved).await?;
                (
                    Some(Self::build_field_editor(host, &module_id, &key)?),
                    Some(format!("{key} = {}", !cur)),
                )
            }
            BuiltinAction::StepConfig {
                module_id,
                key,
                delta,
            } => {
                let current = host
                    .config_manager()
                    .get(&module_id, &key)?
                    .unwrap_or(ConfigValue::Int(0));
                let next_val = match current {
                    ConfigValue::Int(i) => ConfigValue::Int(i + delta as i64),
                    ConfigValue::Float(f) => ConfigValue::Float(f + delta),
                    _ => current,
                };
                let saved = host.config_manager().set(&module_id, &key, next_val)?;
                reg.notify_config_changed(&module_id, &key, &saved).await?;
                (
                    Some(Self::build_field_editor(host, &module_id, &key)?),
                    Some(format!("{key} = {}", saved.display_compact(false))),
                )
            }
            BuiltinAction::SelectChoice {
                module_id,
                key,
                index,
            } => {
                let schema = host
                    .config_manager()
                    .schema(&module_id)
                    .ok_or_else(|| CoreError::UnknownModule(module_id.clone()))?;
                let field = schema
                    .field(&key)
                    .ok_or_else(|| CoreError::UnknownConfigKey {
                        module_id: module_id.clone(),
                        key: key.clone(),
                    })?;
                if let Validator::Choice { options } = &field.validator
                    && let Some(opt) = options.get(index)
                {
                    let saved = host.config_manager().set(
                        &module_id,
                        &key,
                        ConfigValue::String(opt.clone()),
                    )?;
                    reg.notify_config_changed(&module_id, &key, &saved).await?;
                    (
                        Some(Self::build_field_editor(host, &module_id, &key)?),
                        Some(format!("{key} = {opt}")),
                    )
                } else {
                    (None, None)
                }
            }
            BuiltinAction::ResetConfig { module_id, key } => {
                let def = host.config_manager().reset(&module_id, &key)?;
                reg.notify_config_changed(&module_id, &key, &def).await?;
                (
                    Some(Self::build_field_editor(host, &module_id, &key)?),
                    Some("Сброшено по умолчанию".into()),
                )
            }
            BuiltinAction::SetTheme { theme_id } => {
                if theme_id != "__menu__" {
                    let _ = Self::apply_theme(host, &theme_id);
                }
                (Some(Self::build_theme_picker(host)), None)
            }
            BuiltinAction::PromptConfig { module_id, key } => {
                let session_chat = host
                    .ui_engine()
                    .get_session(&cb.session_id)
                    .map(|s| s.chat_id)
                    .or(cb.chat_id)
                    .unwrap_or(cb.user_id);

                let prompt_msg = host
                    .telegram_send(
                        session_chat,
                        &RichBuilder::new()
                            .text("✏️ Отправьте новое значение для ")
                            .code(&format!("{module_id}.{key}"))
                            .text(" (или ")
                            .code("cancel")
                            .text(" для отмены):")
                            .build(),
                        Default::default(),
                    )
                    .await?;

                host.ui_engine().set_pending_prompt(PendingPrompt {
                    user_id: cb.user_id,
                    chat_id: session_chat,
                    module_id,
                    kind: PendingPromptKind::ConfigValue { config_key: key },
                    ui_session_id: cb.session_id.clone(),
                    prompt_message_id: Some(prompt_msg.message_id),
                    created_at: Instant::now(),
                });
                (None, Some("Жду новое значение в чате...".into()))
            }
            _ => (None, None),
        };

        if let Some(view) = next_view {
            host.ui_edit_view(&cb.session_id, view).await?;
        }
        host.ui_answer_callback(&cb.callback_id, toast.as_deref(), false)
            .await
    }
}
