use async_trait::async_trait;
use std::time::Instant;
use xiks_core::{HostBridge, ModuleDriver, Result};
use xiks_types::{
    BuiltinAction, ButtonStyle, Capability, CapabilitySet, CardField, CardStatus, CardView,
    CommandInvocation, CommandSpec, LocalizedText, ModuleManifest, RichBuilder, SecurityLevel,
    SecurityRule, UiButton, UiView,
};

pub struct CoreSysModule {
    manifest: ModuleManifest,
    started_at: Instant,
}

impl Default for CoreSysModule {
    fn default() -> Self {
        Self::new()
    }
}

impl CoreSysModule {
    pub fn new() -> Self {
        let mut m = ModuleManifest::new("core.sys", "System", env!("CARGO_PKG_VERSION"));
        m.author = "Xiks Core".into();
        m.category = "core".into();
        m.icon = Some("⚡".into());
        m.description = LocalizedText::new("Core diagnostics, uptime, and status cards").with(
            "ru",
            "Системная диагностика, пинг и статусная карточка Xiks",
        );
        m.capabilities = CapabilitySet::from_caps([
            Capability::InlineUi,
            Capability::TelegramSend,
            Capability::TelegramMutate,
            Capability::HostControl,
        ]);
        let public_rule = SecurityRule {
            level: SecurityLevel::Public,
            ..Default::default()
        };
        m.commands = vec![
            CommandSpec::new(
                "ping",
                LocalizedText::new("Check bot responsiveness").with("ru", "Проверить отклик ядра"),
            )
            .with_security(public_rule.clone()),
            CommandSpec::new(
                "info",
                LocalizedText::new("Show Xiks status card")
                    .with("ru", "Показать статусную карточку Xiks"),
            )
            .with_aliases(["alive", "xiks"])
            .with_security(public_rule),
        ];
        Self {
            manifest: m,
            started_at: Instant::now(),
        }
    }

    fn format_uptime(&self) -> String {
        let secs = self.started_at.elapsed().as_secs();
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        let s = secs % 60;
        format!("{h:02}:{m:02}:{s:02}")
    }
}

#[async_trait]
impl ModuleDriver for CoreSysModule {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    async fn on_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        let info = host.core_info();
        let reg = host.registry()?;
        let modules = reg.list_modules();
        let enabled_count = modules.iter().filter(|m| m.enabled).count();
        let wasm_count = modules
            .iter()
            .filter(|m| m.manifest.source_kind == xiks_types::ModuleSourceKind::Wasm)
            .count();

        match inv.command.as_str() {
            "ping" => {
                let card = UiView::Card(CardView {
                    title: "Xiks • Pong!".into(),
                    status: CardStatus::Success,
                    description: None,
                    fields: vec![
                        CardField {
                            label: "Uptime".into(),
                            value: self.format_uptime(),
                            code: true,
                        },
                        CardField {
                            label: "Modules".into(),
                            value: format!(
                                "{enabled_count}/{} (WASM: {wasm_count})",
                                modules.len()
                            ),
                            code: true,
                        },
                        CardField {
                            label: "Theme".into(),
                            value: info.theme_id,
                            code: true,
                        },
                    ],
                    collapsible_details: None,
                    rows: vec![vec![
                        UiButton::builtin(
                            "🧩 Команды",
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
            }
            "info" => {
                let mut details = RichBuilder::new();
                details
                    .kv("Prefixes", &info.prefixes.join(" "))
                    .kv("Language", &info.language)
                    .kv(
                        "Inline Bot",
                        info.inline_bot_username.as_deref().unwrap_or("disabled"),
                    );

                let view = UiView::Card(CardView {
                    title: format!("Xiks v{}", info.version),
                    status: CardStatus::Info,
                    description: Some(
                        RichBuilder::new()
                            .italic("Модульный Telegram-юзербот на Rust + grammers")
                            .build(),
                    ),
                    fields: vec![
                        CardField {
                            label: "Uptime".into(),
                            value: self.format_uptime(),
                            code: true,
                        },
                        CardField {
                            label: "Theme".into(),
                            value: info.theme_id,
                            code: true,
                        },
                        CardField {
                            label: "Modules".into(),
                            value: format!("{enabled_count} активных (WASM: {wasm_count})"),
                            code: true,
                        },
                    ],
                    collapsible_details: Some(details.build()),
                    rows: vec![vec![
                        UiButton::builtin(
                            "🧩 Команды",
                            BuiltinAction::OpenHelp {
                                module_id: None,
                                page: 0,
                            },
                        ),
                        UiButton::builtin(
                            "⚙️ Настройки",
                            BuiltinAction::OpenConfig {
                                module_id: None,
                                key: None,
                                page: 0,
                            },
                        ),
                        UiButton::builtin("✖️", BuiltinAction::Close),
                    ]],
                });

                host.emit_view(inv, view).await?;
            }
            _ => {}
        }
        Ok(())
    }
}
