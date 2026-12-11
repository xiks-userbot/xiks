use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use xiks_core::backup::{
    BackupManifest, BackupOptions, BackupSectionSelection, ModuleFilter, RestoreOptions,
    create_backup, inspect_backup, restore_backup,
};
use xiks_core::module_source::{ResolvedCommandSource, resolve_command_source};
use xiks_core::{CoreError, HostBridge, ModuleDriver, Result};
use xiks_types::{
    ArgSpec, BuiltinAction, ButtonStyle, CallbackEvent, Capability, CapabilitySet, CardField,
    CardStatus, CardView, CommandInvocation, CommandSpec, ConfigField, ConfigSchema, ConfigValue,
    CoreInfo, FlagSpec, LocalizedText, ModuleManifest, RichBuilder, RichText, SecurityLevel,
    SecurityRule, UiButton, UiView, Validator,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputDestination {
    File,
    Chat,
    Both,
}

impl OutputDestination {
    fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "file" | "disk" | "local" | "fs" => Ok(Self::File),
            "chat" | "tg" | "telegram" => Ok(Self::Chat),
            "both" | "all" => Ok(Self::Both),
            other => Err(CoreError::Ui(format!(
                "неизвестный режим вывода '{other}' (доступны: file, chat, both)"
            ))),
        }
    }

    fn writes_file(self) -> bool {
        matches!(self, Self::File | Self::Both)
    }

    fn sends_to_chat(self) -> bool {
        matches!(self, Self::Chat | Self::Both)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Chat => "chat",
            Self::Both => "both",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupCallbackPayload {
    id: String,
    payload: String,
}

pub struct CoreBackupModule {
    manifest: ModuleManifest,
}

impl Default for CoreBackupModule {
    fn default() -> Self {
        Self::new()
    }
}

impl CoreBackupModule {
    pub fn new() -> Self {
        let mut m = ModuleManifest::new("core.backup", "Backup Manager", env!("CARGO_PKG_VERSION"));
        m.author = "Xiks Core".into();
        m.category = "core".into();
        m.icon = Some("💾".into());
        m.description = LocalizedText::new(
            "Configurable .tar.gz backup & restore for settings, KV, security, and modules",
        )
        .with(
            "ru",
            "Настраиваемые .tar.gz бэкапы и восстановление конфигов, KV, доступов и модулей",
        );
        m.capabilities = CapabilitySet::from_caps([
            Capability::InlineUi,
            Capability::TelegramRead,
            Capability::TelegramSend,
            Capability::TelegramMutate,
            Capability::HostControl,
            Capability::Storage,
        ]);

        let owner_only = SecurityRule {
            level: SecurityLevel::Owner,
            ..Default::default()
        };

        let shared_selection_flags = || {
            vec![
                FlagSpec::option(
                    "include",
                    Some('i'),
                    LocalizedText::new("Include sections (core,configs,kv,security,modules,toml,sessions,data,all)")
                        .with("ru", "Добавить секции (core,configs,kv,security,modules,toml,sessions,data,all)"),
                ),
                FlagSpec::option(
                    "exclude",
                    Some('x'),
                    LocalizedText::new("Exclude sections")
                        .with("ru", "Исключить секции"),
                ),
                FlagSpec::option(
                    "only",
                    Some('o'),
                    LocalizedText::new("Backup/restore ONLY listed sections")
                        .with("ru", "Взять ТОЛЬКО указанные секции"),
                ),
                FlagSpec::option(
                    "modules",
                    Some('m'),
                    LocalizedText::new("Module filter (id/name list, *, none, -excluded)")
                        .with("ru", "Фильтр модулей (список id/имён, *, none, -исключить)"),
                ),
                FlagSpec::switch(
                    "no-modules",
                    None,
                    LocalizedText::new("Exclude installed modules")
                        .with("ru", "Не включать установленные модули"),
                ),
                FlagSpec::switch(
                    "with-toml",
                    None,
                    LocalizedText::new("Include xiks.toml config file (contains secrets)")
                        .with("ru", "Включить xiks.toml (содержит секреты)"),
                ),
                FlagSpec::switch(
                    "with-sessions",
                    None,
                    LocalizedText::new("Include Telegram .session files")
                        .with("ru", "Включить файлы Telegram-сессий (.session)"),
                ),
                FlagSpec::switch(
                    "dry-run",
                    Some('n'),
                    LocalizedText::new("Preview manifest and counts without writing or mutating")
                        .with("ru", "Предпросмотр состава бэкапа без записи/отправки"),
                ),
            ]
        };

        let mut backup_flags = vec![
            FlagSpec::option(
                "to",
                Some('t'),
                LocalizedText::new("Output destination: file | chat | both")
                    .with("ru", "Куда сохранить: file | chat | both"),
            ),
            FlagSpec::option(
                "path",
                Some('p'),
                LocalizedText::new("Custom file path or target directory on disk")
                    .with("ru", "Путь к файлу или папке на диске"),
            ),
            FlagSpec::option(
                "chat",
                Some('c'),
                LocalizedText::new("Chat target for Telegram upload: saved | here | <chat_id>")
                    .with("ru", "Чат для отправки: saved | here | <chat_id>"),
            ),
        ];
        backup_flags.extend(shared_selection_flags());

        let mut restore_flags = vec![FlagSpec::switch(
            "force",
            Some('f'),
            LocalizedText::new("Overwrite existing module files, xiks.toml, or sessions").with(
                "ru",
                "Перезаписать существующие файлы модулей, xiks.toml и сессии",
            ),
        )];
        restore_flags.extend(shared_selection_flags());

        m.commands = vec![
            CommandSpec::new(
                "backup",
                LocalizedText::new("Create, inspect, or list .tar.gz backups")
                    .with("ru", "Создать, посмотреть или перечислить .tar.gz бэкапы"),
            )
            .with_aliases(["bak", "export"])
            .with_usage("[list|inspect] [-t file|chat|both] [-p path] [-c saved|here|id] [--only/--include/--exclude ...] [-m mod1,mod2]")
            .with_flags(backup_flags)
            .with_args([
                ArgSpec::optional(
                    "subcommand_or_path",
                    LocalizedText::new("Optional 'list', 'inspect', or output path")
                        .with("ru", "Подкоманда (list / inspect) или путь вывода"),
                ),
                ArgSpec::optional(
                    "target",
                    LocalizedText::new("Archive path for 'inspect' (or reply to archive)")
                        .with("ru", "Путь к архиву для inspect"),
                ),
            ])
            .with_security(owner_only.clone()),
            CommandSpec::new(
                "restore",
                LocalizedText::new("Restore settings, KV, security, and modules from backup")
                    .with("ru", "Восстановить настройки, KV, доступы и модули из бэкапа"),
            )
            .with_aliases(["unbak", "import"])
            .with_usage("[path] (или реплаем на .tar.gz) [-f|--force] [-n|--dry-run] [--only/--include/--exclude ...] [-m mod1,mod2]")
            .with_flags(restore_flags)
            .with_args([ArgSpec::optional(
                "archive_path",
                LocalizedText::new("Path to .tar.gz backup or reply to file in chat")
                    .with("ru", "Путь к .tar.gz архиву или реплай на файл в чате"),
            )])
            .with_security(owner_only),
        ];

        m.config_schema = ConfigSchema::new(vec![
            ConfigField::new(
                "output_mode",
                ConfigValue::String("file".into()),
                LocalizedText::new("Default backup destination (file | chat | both)").with(
                    "ru",
                    "Куда сохранять бэкап по умолчанию (file | chat | both)",
                ),
            )
            .with_validator(Validator::Choice {
                options: vec!["file".into(), "chat".into(), "both".into()],
            }),
            ConfigField::new(
                "chat_target",
                ConfigValue::String("saved".into()),
                LocalizedText::new("Default Telegram target chat (saved | current)")
                    .with("ru", "Чат отправки по умолчанию (saved | current)"),
            )
            .with_validator(Validator::Choice {
                options: vec!["saved".into(), "current".into()],
            }),
            ConfigField::new(
                "backup_dir",
                ConfigValue::String("backups".into()),
                LocalizedText::new("Backup directory (relative to data_dir or absolute path)")
                    .with(
                        "ru",
                        "Папка для бэкапов (относительно data_dir или абсолютный путь)",
                    ),
            )
            .with_validator(Validator::String {
                min_len: Some(1),
                max_len: Some(256),
            }),
            ConfigField::new(
                "include_core",
                ConfigValue::Bool(true),
                LocalizedText::new("Include core settings (prefixes, theme, language, ACL)").with(
                    "ru",
                    "Включать базовые настройки ядра (префиксы, тему, язык, доступы)",
                ),
            )
            .with_validator(Validator::Boolean),
            ConfigField::new(
                "include_configs",
                ConfigValue::Bool(true),
                LocalizedText::new("Include module configurations (module_configs)")
                    .with("ru", "Включать настройки модулей"),
            )
            .with_validator(Validator::Boolean),
            ConfigField::new(
                "include_kv",
                ConfigValue::Bool(true),
                LocalizedText::new("Include module KV data and package repositories")
                    .with("ru", "Включать KV-данные модулей и список репозиториев"),
            )
            .with_validator(Validator::Boolean),
            ConfigField::new(
                "include_security",
                ConfigValue::Bool(true),
                LocalizedText::new("Include sudoers users and per-command ACL rules").with(
                    "ru",
                    "Включать sudo-пользователей и точечные правила доступа",
                ),
            )
            .with_validator(Validator::Boolean),
            ConfigField::new(
                "include_modules",
                ConfigValue::Bool(true),
                LocalizedText::new("Include installed WASM/Python modules and their files")
                    .with("ru", "Включать установленные WASM/Python-модули и их файлы"),
            )
            .with_validator(Validator::Boolean),
            ConfigField::new(
                "modules_filter",
                ConfigValue::String("*".into()),
                LocalizedText::new("Module filter: '*', 'none', 'mod1,mod2', or '*, -excluded'")
                    .with(
                        "ru",
                        "Фильтр модулей: '*', 'none', 'mod1,mod2' или '*, -исключить'",
                    ),
            )
            .with_validator(Validator::String {
                min_len: Some(1),
                max_len: Some(512),
            }),
            ConfigField::new(
                "include_toml",
                ConfigValue::Bool(false),
                LocalizedText::new("Include xiks.toml (contains API hash / bot token)")
                    .with("ru", "Включать xiks.toml (содержит API hash и токен бота)"),
            )
            .with_validator(Validator::Boolean),
            ConfigField::new(
                "include_sessions",
                ConfigValue::Bool(false),
                LocalizedText::new("Include Telegram session files (user.session / bot.session)")
                    .with(
                        "ru",
                        "Включать файлы Telegram-сессий (user.session / bot.session)",
                    ),
            )
            .with_validator(Validator::Boolean),
        ]);

        Self { manifest: m }
    }

    fn sections_from_config(host: &HostBridge) -> BackupSectionSelection {
        BackupSectionSelection {
            core: cfg_bool(host, "include_core", true),
            configs: cfg_bool(host, "include_configs", true),
            kv: cfg_bool(host, "include_kv", true),
            security: cfg_bool(host, "include_security", true),
            modules: cfg_bool(host, "include_modules", true),
            toml: cfg_bool(host, "include_toml", false),
            sessions: cfg_bool(host, "include_sessions", false),
        }
    }

    fn apply_selection_flags(
        inv: &CommandInvocation,
        sections: &mut BackupSectionSelection,
        modules: &mut ModuleFilter,
    ) -> Result<()> {
        if let Some(only_raw) = flag_opt(inv, "only", Some("o")) {
            *sections = BackupSectionSelection::none();
            sections.apply_spec_list(only_raw, true)?;
        }
        if let Some(inc_raw) = flag_opt(inv, "include", Some("i")) {
            sections.apply_spec_list(inc_raw, true)?;
        }
        if let Some(exc_raw) = flag_opt(inv, "exclude", Some("x")) {
            sections.apply_spec_list(exc_raw, false)?;
        }
        if flag_set(inv, "with-toml", None) {
            sections.toml = true;
        }
        if flag_set(inv, "with-sessions", None) {
            sections.sessions = true;
        }
        if flag_set(inv, "no-modules", None) {
            sections.modules = false;
            *modules = ModuleFilter::parse("none");
        } else if let Some(mod_raw) = flag_opt(inv, "modules", Some("m")) {
            *modules = ModuleFilter::parse(mod_raw);
            if !modules.none && flag_opt(inv, "exclude", Some("x")).is_none() {
                // Passing `-m <mod>` explicitly opts into backing up/restoring those modules
                // even when `include_modules` defaults to false in config.
                sections.modules = true;
            }
        }
        Ok(())
    }

    fn resolve_backup_dir(info: &CoreInfo, configured_dir: &str) -> PathBuf {
        let p = Path::new(configured_dir.trim());
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            Path::new(&info.data_dir).join(p)
        }
    }

    fn resolve_output_file_path(
        info: &CoreInfo,
        configured_dir: &str,
        explicit_path: Option<&str>,
        default_name: &str,
    ) -> PathBuf {
        match explicit_path.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                let p = PathBuf::from(raw);
                if p.is_dir() || raw.ends_with('/') || raw.ends_with('\\') {
                    p.join(default_name)
                } else {
                    p
                }
            }
            None => Self::resolve_backup_dir(info, configured_dir).join(default_name),
        }
    }

    fn resolve_target_chat(host: &HostBridge, inv: &CommandInvocation) -> Result<i64> {
        let info = host.core_info();
        let fallback_mode = cfg_str(host, "chat_target", "saved");
        let spec = flag_opt(inv, "chat", Some("c")).unwrap_or(fallback_mode.as_str());
        match spec.trim().to_ascii_lowercase().as_str() {
            "saved" | "self" | "me" => {
                if info.owner_id != 0 {
                    Ok(info.owner_id)
                } else {
                    Ok(inv.message.chat_id)
                }
            }
            "here" | "current" | "chat" => Ok(inv.message.chat_id),
            other => other.parse::<i64>().map_err(|_| {
                CoreError::Ui(format!(
                    "некорректная цель чата '{other}' (ожидается saved, here или числовой ID)"
                ))
            }),
        }
    }

    fn format_sections_list(sections: &[xiks_core::backup::BackupSection]) -> String {
        if sections.is_empty() {
            "—".into()
        } else {
            sections
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        }
    }

    fn build_manifest_card(
        title: &str,
        status: CardStatus,
        manifest: &BackupManifest,
        extra_fields: Vec<CardField>,
        warnings: &[String],
        rows: Vec<Vec<UiButton>>,
    ) -> UiView {
        let mut fields = extra_fields;
        fields.push(CardField {
            label: "Секции".into(),
            value: Self::format_sections_list(&manifest.sections),
            code: true,
        });
        fields.push(CardField {
            label: "Данные".into(),
            value: format!(
                "core: {}, cfg: {}, kv: {}, sec: {}+{}, toml: {}, sess: {}",
                manifest.counts.core_settings,
                manifest.counts.module_configs,
                manifest.counts.kv_entries,
                manifest.counts.security_users,
                manifest.counts.targeted_rules,
                if manifest.counts.toml { "yes" } else { "no" },
                manifest.counts.sessions
            ),
            code: true,
        });
        fields.push(CardField {
            label: "Модули".into(),
            value: if manifest.module_ids.is_empty() {
                format!("0 (файлов: {})", manifest.counts.module_files)
            } else {
                format!(
                    "{} (файлов: {}): {}",
                    manifest.counts.modules,
                    manifest.counts.module_files,
                    manifest.module_ids.join(", ")
                )
            },
            code: false,
        });

        let details = if warnings.is_empty() {
            None
        } else {
            let mut rb = RichBuilder::new();
            rb.bold("Предупреждения:").newline();
            for w in warnings {
                rb.text("  • ").text(w).newline();
            }
            Some(rb.build())
        };

        UiView::Card(CardView {
            title: title.to_string(),
            status,
            description: None,
            fields,
            collapsible_details: details,
            rows,
        })
    }

    async fn handle_list_backups(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        let info = host.core_info();
        let dir = Self::resolve_backup_dir(&info, &cfg_str(host, "backup_dir", "backups"));
        let mut entries = Vec::new();
        if dir.is_dir() {
            for ent in std::fs::read_dir(&dir)? {
                let ent = ent?;
                let path = ent.path();
                if path.is_file()
                    && path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.ends_with(".tar.gz") || n.ends_with(".tgz"))
                {
                    let len = ent.metadata().map(|m| m.len()).unwrap_or(0);
                    entries.push((path, len));
                }
            }
        }
        entries.sort_by(|a, b| b.0.cmp(&a.0));

        let mut body = RichBuilder::new();
        if entries.is_empty() {
            body.italic("Локальных архивов пока нет.");
        } else {
            for (path, len) in entries.iter().take(20) {
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("archive.tar.gz");
                body.text("  • ")
                    .code(name)
                    .text(&format!(" ({} КБ)\n", len.div_ceil(1024)));
            }
        }

        let card = UiView::Card(CardView {
            title: "💾 Локальные бэкапы".into(),
            status: CardStatus::Info,
            description: None,
            fields: vec![
                CardField {
                    label: "Папка".into(),
                    value: dir.display().to_string(),
                    code: true,
                },
                CardField {
                    label: "Архивов".into(),
                    value: entries.len().to_string(),
                    code: true,
                },
            ],
            collapsible_details: Some(body.build()),
            rows: vec![vec![
                UiButton::builtin(
                    "⚙️ Настроить бэкап",
                    BuiltinAction::OpenConfig {
                        module_id: Some(self.manifest.id.clone()),
                        key: None,
                        page: 0,
                    },
                )
                .with_style(ButtonStyle::Primary),
                UiButton::builtin("✖️ Закрыть", BuiltinAction::Close)
                    .with_style(ButtonStyle::Danger),
            ]],
        });
        host.emit_view(inv, card).await?;
        Ok(())
    }

    async fn read_archive_from_path_or_reply(
        &self,
        host: &HostBridge,
        inv: &CommandInvocation,
        explicit: Option<&str>,
    ) -> Result<(String, Vec<u8>)> {
        let Some(source) = resolve_command_source(host, &inv.message, explicit).await? else {
            return Err(CoreError::Ui(
                "укажите путь к .tar.gz архиву или отправьте команду реплаем на файл бэкапа в чате"
                    .into(),
            ));
        };
        match source {
            ResolvedCommandSource::LocalPath(p) => {
                let bytes = std::fs::read(&p)?;
                Ok((p, bytes))
            }
            ResolvedCommandSource::Media(m) => {
                let label = m.file_name.unwrap_or_else(|| "chat_backup.tar.gz".into());
                Ok((format!("chat:{label}"), m.bytes))
            }
            ResolvedCommandSource::Url(_) | ResolvedCommandSource::ReplyText(_) => {
                Err(CoreError::Ui(
                    "ожидается локальный путь к .tar.gz или реплай на документ бэкапа в чате"
                        .into(),
                ))
            }
        }
    }

    async fn handle_inspect(
        &self,
        host: &HostBridge,
        inv: &CommandInvocation,
        explicit: Option<&str>,
    ) -> Result<()> {
        let (label, bytes) = self
            .read_archive_from_path_or_reply(host, inv, explicit)
            .await?;
        let inspection = inspect_backup(&bytes)?;
        let card = Self::build_manifest_card(
            "🔎 Инспекция бэкапа",
            CardStatus::Info,
            &inspection.manifest,
            vec![
                CardField {
                    label: "Источник".into(),
                    value: label,
                    code: true,
                },
                CardField {
                    label: "Размер архива".into(),
                    value: format!("{} байт (файлов: {})", bytes.len(), inspection.raw_files),
                    code: true,
                },
            ],
            &[],
            vec![vec![
                UiButton::builtin("✖️ Закрыть", BuiltinAction::Close)
                    .with_style(ButtonStyle::Danger),
            ]],
        );
        host.emit_view(inv, card).await?;
        Ok(())
    }

    async fn handle_backup_create(
        &self,
        host: &HostBridge,
        inv: &CommandInvocation,
        positional_path: Option<&str>,
    ) -> Result<()> {
        let info = host.core_info();
        let storage = host.storage()?;

        let mut sections = Self::sections_from_config(host);
        let mut modules = ModuleFilter::parse(&cfg_str(host, "modules_filter", "*"));
        Self::apply_selection_flags(inv, &mut sections, &mut modules)?;

        let explicit_path = flag_opt(inv, "path", Some("p")).or(positional_path);
        let explicit_chat = flag_opt(inv, "chat", Some("c"));
        let configured_mode = OutputDestination::parse(&cfg_str(host, "output_mode", "file"))?;
        let dest = if let Some(raw_to) = flag_opt(inv, "to", Some("t")) {
            OutputDestination::parse(raw_to)?
        } else if explicit_path.is_some() && explicit_chat.is_some() {
            OutputDestination::Both
        } else if explicit_chat.is_some() {
            OutputDestination::Chat
        } else if explicit_path.is_some() {
            OutputDestination::File
        } else {
            configured_mode
        };

        let dry_run = flag_set(inv, "dry-run", Some("n"));
        let created = create_backup(
            storage,
            &info,
            &BackupOptions {
                sections,
                modules,
                scope_config_and_kv_to_filtered_modules: true,
            },
        )?;

        let mut fields = vec![
            CardField {
                label: "Режим".into(),
                value: if dry_run {
                    format!("dry-run ({})", dest.as_str())
                } else {
                    dest.as_str().to_string()
                },
                code: true,
            },
            CardField {
                label: "Архив".into(),
                value: format!(
                    "{} ({} байт)",
                    created.file_name,
                    created.archive_bytes.len()
                ),
                code: true,
            },
        ];

        let mut saved_file_path: Option<PathBuf> = None;
        if !dry_run && dest.writes_file() {
            let out_path = Self::resolve_output_file_path(
                &info,
                &cfg_str(host, "backup_dir", "backups"),
                explicit_path,
                &created.file_name,
            );
            if let Some(parent) = out_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&out_path, &created.archive_bytes)?;
            fields.push(CardField {
                label: "Файл на диске".into(),
                value: out_path.display().to_string(),
                code: true,
            });
            saved_file_path = Some(out_path);
        }

        if !dry_run && dest.sends_to_chat() {
            let target_chat = Self::resolve_target_chat(host, inv)?;
            let caption = Self::format_chat_caption(&created.file_name, &created.manifest);
            host.telegram_send_document(
                target_chat,
                &created.file_name,
                created.archive_bytes.clone(),
                &caption,
                Default::default(),
            )
            .await?;
            fields.push(CardField {
                label: "Отправлено в чат".into(),
                value: target_chat.to_string(),
                code: true,
            });
        }

        let mut action_row = vec![
            UiButton::builtin(
                "⚙️ Настроить бэкап",
                BuiltinAction::OpenConfig {
                    module_id: Some(self.manifest.id.clone()),
                    key: None,
                    page: 0,
                },
            )
            .with_style(ButtonStyle::Primary),
        ];
        if let Some(saved_path) = &saved_file_path
            && !dest.sends_to_chat()
        {
            action_row.push(UiButton::callback(
                "📤 В этот чат",
                "send_file",
                saved_path.to_string_lossy().to_string(),
            ));
        }
        action_row.push(
            UiButton::builtin("✖️ Закрыть", BuiltinAction::Close).with_style(ButtonStyle::Danger),
        );

        let title = if dry_run {
            "🧪 Бэкап (предпросмотр)"
        } else {
            "💾 Бэкап создан"
        };
        let card = Self::build_manifest_card(
            title,
            CardStatus::Success,
            &created.manifest,
            fields,
            &created.warnings,
            vec![action_row],
        );
        host.emit_view(inv, card).await?;
        Ok(())
    }

    fn format_chat_caption(file_name: &str, manifest: &BackupManifest) -> RichText {
        let mut rb = RichBuilder::new();
        rb.bold("💾 Xiks Backup ")
            .code(file_name)
            .newline()
            .kv("Секции", &Self::format_sections_list(&manifest.sections))
            .kv(
                "Модулей",
                &format!(
                    "{} ({})",
                    manifest.counts.modules,
                    if manifest.module_ids.is_empty() {
                        "—".into()
                    } else {
                        manifest.module_ids.join(", ")
                    }
                ),
            );
        rb.build()
    }

    async fn handle_restore(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        let info = host.core_info();
        let storage = host.storage()?;
        let explicit = inv.args.first().map(String::as_str);
        let (label, bytes) = self
            .read_archive_from_path_or_reply(host, inv, explicit)
            .await?;

        // Defaults for restore: inspect what's in the archive first unless restricted/expanded by flags;
        // dangerous files (`toml`, `sessions`) still require explicit `--with-toml`/`--with-sessions` or `--only`/`--include`.
        let mut sections = BackupSectionSelection::default();
        let mut modules = ModuleFilter::all();
        Self::apply_selection_flags(inv, &mut sections, &mut modules)?;

        let overwrite = flag_set(inv, "force", Some("f"));
        let dry_run = flag_set(inv, "dry-run", Some("n"));

        let mut summary = restore_backup(
            storage,
            &info,
            &bytes,
            &RestoreOptions {
                sections: sections.clone(),
                modules,
                overwrite_files: overwrite,
                dry_run,
            },
        )?;

        if !dry_run {
            if sections.core
                && let Ok(Some(restored_core)) = storage.core_get::<CoreInfo>("core_info")
            {
                let _ = host.config_manager().update_core_info(|c| {
                    c.prefixes = restored_core.prefixes;
                    c.language = restored_core.language;
                    c.theme_id = restored_core.theme_id;
                    c.ui_access = restored_core.ui_access;
                    c.command_access = restored_core.command_access;
                    c.auto_clean_ui = restored_core.auto_clean_ui;
                });
            }

            if sections.modules {
                let reg = host.registry()?;
                for rec in &summary.restored_modules {
                    if let Err(err) = reg
                        .load_location_with_options(
                            &rec.location,
                            Some(rec.granted_caps.clone()),
                            overwrite,
                        )
                        .await
                    {
                        summary.warnings.push(format!(
                            "Запись модуля '{}' восстановлена, но hot-load вернул: {err}",
                            rec.module_id
                        ));
                    } else if !rec.enabled {
                        let _ = reg.set_enabled(&rec.module_id, false);
                    }
                }
            }
        }

        let mut details = RichBuilder::new();
        details
            .kv(
                "Загружено в БД",
                &format!(
                    "core={}, cfg={}, kv={}, users={}, rules={}, mods={}",
                    summary.stats.core_settings,
                    summary.stats.module_configs,
                    summary.stats.kv_entries,
                    summary.stats.security_users,
                    summary.stats.targeted_rules,
                    summary.stats.modules
                ),
            )
            .kv("Файлов на диске", &summary.restored_files.len().to_string());
        if !summary.skipped.is_empty() {
            details.newline().bold("Пропущено:").newline();
            for s in &summary.skipped {
                details.text("  • ").text(s).newline();
            }
        }
        if !summary.warnings.is_empty() {
            details.newline().bold("Предупреждения:").newline();
            for w in &summary.warnings {
                details.text("  • ").text(w).newline();
            }
        }

        let card = UiView::Card(CardView {
            title: if dry_run {
                "🧪 Предпросмотр восстановления".into()
            } else {
                "✅ Бэкап восстановлен".into()
            },
            status: if summary.warnings.is_empty() {
                CardStatus::Success
            } else {
                CardStatus::Warning
            },
            description: None,
            fields: vec![
                CardField {
                    label: "Источник".into(),
                    value: label,
                    code: true,
                },
                CardField {
                    label: "Секции".into(),
                    value: Self::format_sections_list(&sections.enabled_sections()),
                    code: true,
                },
                CardField {
                    label: "Модулей".into(),
                    value: summary.restored_modules.len().to_string(),
                    code: true,
                },
            ],
            collapsible_details: Some(details.build()),
            rows: vec![vec![
                UiButton::builtin(
                    "🧩 Модули",
                    BuiltinAction::OpenHelp {
                        module_id: None,
                        page: 0,
                    },
                ),
                UiButton::builtin("✖️ Закрыть", BuiltinAction::Close)
                    .with_style(ButtonStyle::Danger),
            ]],
        });
        host.emit_view(inv, card).await?;
        Ok(())
    }
}

#[async_trait]
impl ModuleDriver for CoreBackupModule {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    async fn on_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        match inv.command.as_str() {
            "backup" => match inv.args.first().map(|s| s.to_ascii_lowercase()).as_deref() {
                Some("list" | "ls") => self.handle_list_backups(host, inv).await?,
                Some("inspect" | "info" | "check") => {
                    let target = inv.args.get(1).map(String::as_str);
                    self.handle_inspect(host, inv, target).await?;
                }
                Some("create") => {
                    let target = inv.args.get(1).map(String::as_str);
                    self.handle_backup_create(host, inv, target).await?;
                }
                Some(arg0) => {
                    self.handle_backup_create(host, inv, Some(arg0)).await?;
                }
                None => {
                    self.handle_backup_create(host, inv, None).await?;
                }
            },
            "restore" => {
                self.handle_restore(host, inv).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn on_callback(&self, host: &HostBridge, cb: &CallbackEvent) -> Result<()> {
        let parsed: BackupCallbackPayload = serde_json::from_str(&cb.payload)?;
        if parsed.id == "send_file" {
            let info = host.core_info();
            let path = PathBuf::from(&parsed.payload);
            let file_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|n| n.ends_with(".tar.gz") || n.ends_with(".tgz"))
                .ok_or_else(|| CoreError::Ui("некорректный путь к файлу бэкапа".into()))?
                .to_string();
            if !path.is_file() {
                host.ui_answer_callback(
                    &cb.callback_id,
                    Some("Файл бэкапа не найден на диске"),
                    true,
                )
                .await?;
                return Ok(());
            }
            let bytes = std::fs::read(&path)?;
            let inspection = inspect_backup(&bytes)?;
            let target_chat = cb
                .chat_id
                .or_else(|| {
                    host.ui_engine()
                        .get_session(&cb.session_id)
                        .map(|s| s.chat_id)
                })
                .filter(|&id| id != 0)
                .unwrap_or(info.owner_id);
            let caption = Self::format_chat_caption(&file_name, &inspection.manifest);
            host.telegram_send_document(
                target_chat,
                &file_name,
                bytes,
                &caption,
                Default::default(),
            )
            .await?;
            host.ui_answer_callback(&cb.callback_id, Some("Бэкап отправлен в чат"), false)
                .await?;
        }
        Ok(())
    }
}

fn cfg_bool(host: &HostBridge, key: &str, default: bool) -> bool {
    host.config_get(key)
        .ok()
        .flatten()
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

fn cfg_str(host: &HostBridge, key: &str, default: &str) -> String {
    host.config_get(key)
        .ok()
        .flatten()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| default.to_string())
}

fn flag_opt<'a>(inv: &'a CommandInvocation, long: &str, short: Option<&str>) -> Option<&'a str> {
    inv.flag_value(long)
        .or_else(|| short.and_then(|s| inv.flag_value(s)))
}

fn flag_set(inv: &CommandInvocation, long: &str, short: Option<&str>) -> bool {
    inv.has_flag(long) || short.is_some_and(|s| inv.has_flag(s))
}
