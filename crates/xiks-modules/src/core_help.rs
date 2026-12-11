use async_trait::async_trait;
use xiks_core::{HostBridge, ModuleDriver, ModuleSummary, Result};
use xiks_types::{
    ArgSpec, BuiltinAction, ButtonStyle, CallbackEvent, Capability, CapabilitySet,
    CommandInvocation, CommandSpec, FormView, ListEntry, LocalizedText, ModuleManifest,
    ModuleSourceKind, PagedListView, RichBuilder, SecurityLevel, SecurityRule, UiButton, UiView,
};

pub struct CoreHelpModule {
    manifest: ModuleManifest,
}

impl Default for CoreHelpModule {
    fn default() -> Self {
        Self::new()
    }
}

impl CoreHelpModule {
    pub fn new() -> Self {
        let mut m = ModuleManifest::new("core.help", "Help", env!("CARGO_PKG_VERSION"));
        m.author = "Xiks Core".into();
        m.category = "core".into();
        m.icon = Some("📚".into());
        m.description = LocalizedText::new("Interactive categorized module & command browser")
            .with("ru", "Интерактивный справочник модулей и команд");
        m.capabilities = CapabilitySet::from_caps([
            Capability::InlineUi,
            Capability::TelegramSend,
            Capability::TelegramMutate,
            Capability::HostControl,
        ]);
        m.commands = vec![
            CommandSpec::new(
                "help",
                LocalizedText::new("Browse modules and commands")
                    .with("ru", "Список модулей и помощь по командам"),
            )
            .with_aliases(["h", "помощь"])
            .with_usage("[module_or_command]")
            .with_security(SecurityRule {
                level: SecurityLevel::Public,
                ..Default::default()
            })
            .with_args([ArgSpec::optional(
                "module_or_command",
                LocalizedText::new("Module ID/name or command name")
                    .with("ru", "ID/имя модуля или команда"),
            )]),
        ];
        Self { manifest: m }
    }

    fn build_modules_list(host: &HostBridge, modules: &[ModuleSummary], page: u32) -> UiView {
        let info = host.core_info();
        let lang = info.language.as_str();
        let prefix = info.prefixes.first().map(String::as_str).unwrap_or(".");
        let total_cmds: usize = modules.iter().map(|m| m.manifest.commands.len()).sum();

        let items = modules
            .iter()
            .map(|summary| {
                let m = &summary.manifest;
                let source_badge = match m.source_kind {
                    ModuleSourceKind::Builtin => "⚡",
                    ModuleSourceKind::Wasm => "🦀",
                    ModuleSourceKind::HikkaBridge => "🐍",
                    ModuleSourceKind::PyrogramBridge => "🔥",
                    ModuleSourceKind::ExternalBridge => "🔌",
                };
                let icon = m.icon.as_deref().unwrap_or(source_badge);
                let state_badge = if summary.enabled { "" } else { " (off)" };
                let cmd_preview = m
                    .commands
                    .iter()
                    .take(3)
                    .map(|c| format!("{prefix}{}", c.name))
                    .collect::<Vec<_>>()
                    .join(" ");

                ListEntry {
                    title: format!("{}{}", m.name, state_badge),
                    subtitle: if cmd_preview.is_empty() {
                        Some(m.description.resolve(lang).to_string())
                    } else {
                        Some(cmd_preview)
                    },
                    badge: Some(icon.to_string()),
                    button: Some(UiButton::builtin(
                        format!("{icon} {}", m.name),
                        BuiltinAction::OpenHelp {
                            module_id: Some(m.id.clone()),
                            page: 0,
                        },
                    )),
                }
            })
            .collect();

        let mut header = RichBuilder::new();
        header
            .text("Модулей: ")
            .bold(&modules.len().to_string())
            .text("  •  Команд: ")
            .bold(&total_cmds.to_string())
            .text("  •  Префикс: ")
            .code(prefix);

        UiView::PagedList(PagedListView {
            title: "Xiks • Каталог модулей".into(),
            header: Some(header.build()),
            items,
            page,
            per_page: 8,
            extra_rows: vec![vec![
                UiButton::builtin(
                    "⚙️ Config Studio (.cfg)",
                    BuiltinAction::OpenConfig {
                        module_id: None,
                        key: None,
                        page: 0,
                    },
                )
                .with_style(ButtonStyle::Primary),
            ]],
            columns: 2,
        })
    }

    fn build_module_detail(host: &HostBridge, summary: &ModuleSummary) -> UiView {
        let info = host.core_info();
        let lang = info.language.as_str();
        let prefix = info.prefixes.first().map(String::as_str).unwrap_or(".");
        let m = &summary.manifest;

        let mut rb = RichBuilder::new();
        let desc = m.description.resolve(lang);
        if !desc.is_empty() {
            rb.italic(desc).newline().newline();
        }
        rb.kv("ID", &m.id)
            .kv("Версия", &m.version)
            .kv("Источник", &format!("{:?}", m.source_kind));
        if !m.author.is_empty() {
            rb.kv("Автор", &m.author);
        }

        if !m.commands.is_empty() {
            rb.newline().bold("Команды:").newline();
            for cmd in &m.commands {
                if cmd.hidden {
                    continue;
                }
                let usage = cmd
                    .usage
                    .as_deref()
                    .map(|u| format!(" {u}"))
                    .unwrap_or_default();
                rb.text("  • ")
                    .code(&format!("{prefix}{}{usage}", cmd.name));
                if !cmd.aliases.is_empty() {
                    rb.text(" (").italic(&cmd.aliases.join(", ")).text(")");
                }
                let doc = cmd.summary.resolve(lang);
                if !doc.is_empty() {
                    rb.text(" — ").text(doc);
                }
                rb.newline();
            }
        }

        if !m.watchers.is_empty() || !m.loops.is_empty() {
            rb.newline()
                .text("Watchers: ")
                .code(&m.watchers.len().to_string())
                .text("  •  Loops: ")
                .code(&m.loops.len().to_string());
        }

        let mut row1 = Vec::new();
        if !m.config_schema.fields.is_empty() {
            row1.push(
                UiButton::builtin(
                    "⚙️ Настроить",
                    BuiltinAction::OpenConfig {
                        module_id: Some(m.id.clone()),
                        key: None,
                        page: 0,
                    },
                )
                .with_style(ButtonStyle::Primary),
            );
        }
        if m.source_kind != ModuleSourceKind::Builtin {
            let toggle_label = if summary.enabled {
                "⏸️ Отключить"
            } else {
                "▶️ Включить"
            };
            row1.push(UiButton::builtin(
                toggle_label,
                BuiltinAction::ToggleModule {
                    module_id: m.id.clone(),
                },
            ));
        }

        let mut rows = Vec::new();
        if !row1.is_empty() {
            rows.push(row1);
        }
        rows.push(vec![
            UiButton::builtin(
                "◀️ Список модулей",
                BuiltinAction::OpenHelp {
                    module_id: None,
                    page: 0,
                },
            ),
            UiButton::builtin("✖️ Закрыть", BuiltinAction::Close).with_style(ButtonStyle::Danger),
        ]);

        let icon = m.icon.as_deref().unwrap_or("🧩");
        UiView::Form(FormView {
            title: format!("{icon} {}", m.name),
            subtitle: Some(if summary.enabled {
                "Активен".into()
            } else {
                "Отключён".into()
            }),
            body: rb.build(),
            rows,
            footer: None,
        })
    }
}

#[async_trait]
impl ModuleDriver for CoreHelpModule {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    async fn on_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        let reg = host.registry()?;
        let modules = reg.list_modules();

        let view = if let Some(query) = inv.args.first() {
            let prefixes = host.core_info().prefixes;
            let stripped = prefixes
                .iter()
                .filter(|p| !p.is_empty() && query.starts_with(p.as_str()))
                .max_by_key(|p| p.len())
                .map(|p| &query[p.len()..])
                .unwrap_or(query.as_str());
            let q = stripped.to_lowercase();
            let found = modules
                .iter()
                .find(|s| {
                    s.manifest.id.eq_ignore_ascii_case(&q)
                        || s.manifest.name.eq_ignore_ascii_case(&q)
                })
                .or_else(|| {
                    reg.resolve_command(&q)
                        .and_then(|(mid, _)| modules.iter().find(|s| s.manifest.id == mid))
                });
            match found {
                Some(summary) => Self::build_module_detail(host, summary),
                None => Self::build_modules_list(host, &modules, 0),
            }
        } else {
            Self::build_modules_list(host, &modules, 0)
        };

        host.emit_view(inv, view).await?;
        Ok(())
    }

    async fn on_callback(&self, host: &HostBridge, cb: &CallbackEvent) -> Result<()> {
        let action: BuiltinAction = serde_json::from_str(&cb.payload)?;
        let reg = host.registry()?;
        let modules = reg.list_modules();

        let next_view = match action {
            BuiltinAction::OpenHelp {
                module_id: Some(id),
                ..
            } => modules
                .iter()
                .find(|m| m.manifest.id == id)
                .map(|s| Self::build_module_detail(host, s))
                .unwrap_or_else(|| Self::build_modules_list(host, &modules, 0)),
            BuiltinAction::OpenHelp {
                module_id: None,
                page,
            } => Self::build_modules_list(host, &modules, page),
            BuiltinAction::Back => Self::build_modules_list(host, &modules, 0),
            _ => return Ok(()),
        };

        host.ui_edit_view(&cb.session_id, next_view).await?;
        host.ui_answer_callback(&cb.callback_id, None, false).await
    }
}
