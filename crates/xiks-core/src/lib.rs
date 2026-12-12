pub mod backup;
pub mod config;
pub mod dispatcher;
pub mod error;
pub mod module_source;
pub mod plugin;
pub mod rust_builder;
pub mod security;
pub mod storage;
pub mod telegram;
pub mod terminal;
pub mod ui;

pub use config::ConfigManager;
pub use dispatcher::{Dispatcher, parse_command, parse_pipeline};
pub use error::{CoreError, Result};
pub use plugin::{
    DynamicModuleLoader, HostBridge, HttpRequest, HttpResponse, IoCapture, ModuleDriver,
    ModuleRegistry, ModuleSummary,
};
pub use security::SecurityManager;
pub use storage::{ModuleRecord, Storage};
pub use telegram::{
    CompiledButton, CompiledButtonAction, CompiledInlineResult, MemoryTelegramGateway,
    RecordedTelegramCall, TelegramGateway,
};
pub use terminal::{TermSnapshot, TermSpawnOptions, TerminalManager};
pub use ui::{
    PendingPrompt, PendingPromptKind, UiEngine, UiSession, render_text_with_theme,
    render_with_theme,
};

use std::sync::Arc;
use xiks_types::CoreInfo;

/// Assembled Xiks Core runtime owning persistence, configuration, security, UI, and plugins.
pub struct XiksCore {
    pub storage: Storage,
    pub config: ConfigManager,
    pub security: SecurityManager,
    pub ui: UiEngine,
    pub terminal: TerminalManager,
    pub registry: Arc<ModuleRegistry>,
    pub dispatcher: Arc<Dispatcher>,
}

impl XiksCore {
    pub fn boot(
        storage: Storage,
        initial_core: CoreInfo,
        telegram: Arc<dyn TelegramGateway>,
    ) -> Result<Self> {
        let config = ConfigManager::new(storage.clone(), initial_core)?;
        let security = SecurityManager::new(storage.clone(), config.clone());
        let ui = UiEngine::new(config.clone(), security.clone(), Arc::clone(&telegram));
        let registry = ModuleRegistry::new(
            storage.clone(),
            config.clone(),
            security.clone(),
            ui.clone(),
            Arc::clone(&telegram),
        );
        let terminal = registry.terminal().clone();
        let dispatcher = Arc::new(Dispatcher::new(
            config.clone(),
            security.clone(),
            ui.clone(),
            Arc::clone(&registry),
        ));
        Ok(Self {
            storage,
            config,
            security,
            ui,
            terminal,
            registry,
            dispatcher,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use xiks_types::{
        CallbackEvent, Capability, CapabilitySet, ChatKind, CommandInvocation, CommandSpec,
        ConfigField, ConfigSchema, ConfigValue, FormView, IncomingMessage, ModuleManifest,
        RichText, SecurityLevel, SecurityRule, UiButton, UiView, Validator,
    };

    struct DummyMod {
        manifest: ModuleManifest,
        hits: AtomicUsize,
    }

    #[async_trait]
    impl ModuleDriver for DummyMod {
        fn manifest(&self) -> &ModuleManifest {
            &self.manifest
        }

        async fn on_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
            self.hits.fetch_add(1, Ordering::Relaxed);
            let greeting = host
                .config_get("greeting")?
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "hi".into());
            let view = UiView::Form(FormView {
                title: "Greeting".into(),
                subtitle: None,
                body: RichText::plain(format!("{greeting} {}", inv.args.join(" "))),
                rows: vec![vec![UiButton::callback("Click me", "poke", "42")]],
                footer: None,
            });
            host.ui_send_view(
                inv.message.sender_id.unwrap_or(1),
                inv.message.chat_id,
                None,
                if inv.message.is_outgoing {
                    Some(inv.message.message_id)
                } else {
                    None
                },
                view,
            )
            .await?;
            Ok(())
        }

        async fn on_callback(&self, host: &HostBridge, cb: &CallbackEvent) -> Result<()> {
            host.ui_answer_callback(&cb.callback_id, Some("Poked!"), false)
                .await
        }
    }

    fn make_manifest() -> ModuleManifest {
        let mut m = ModuleManifest::new("test.dummy", "Dummy", "0.1.0");
        m.capabilities = CapabilitySet::from_caps([
            Capability::InlineUi,
            Capability::Storage,
            Capability::TelegramSend,
            Capability::TelegramMutate,
        ]);
        m.commands.push(
            CommandSpec::new("greet", "Say hello")
                .with_aliases(["hi"])
                .with_security(SecurityRule {
                    level: SecurityLevel::Sudo,
                    ..Default::default()
                }),
        );
        m.config_schema = ConfigSchema::new(vec![
            ConfigField::new("greeting", ConfigValue::String("Привет".into()), "Greeting")
                .with_validator(Validator::String {
                    min_len: Some(1),
                    max_len: Some(40),
                }),
        ]);
        m
    }

    #[tokio::test]
    async fn end_to_end_command_inline_ui_callback_and_security() {
        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 100,
                inline_bot_username: Some("xiks_helper_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();

        let dummy = Arc::new(DummyMod {
            manifest: make_manifest(),
            hits: AtomicUsize::new(0),
        });
        core.registry
            .register_module(dummy.clone(), "builtin".into(), None, true)
            .await
            .unwrap();

        // Non-sudo stranger cannot run Sudo command.
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 500,
                chat_kind: ChatKind::Group,
                chat_title: None,
                message_id: 1,
                sender_id: Some(999),
                sender_name: None,
                sender_username: None,
                is_outgoing: false,
                text: ".hi world".into(),
                reply_to_msg_id: None,
                timestamp: 0,
            })
            .await
            .unwrap();
        assert_eq!(dummy.hits.load(Ordering::Relaxed), 0);

        // Grant Sudo and invoke via alias.
        core.security
            .set_user_level(999, SecurityLevel::Sudo, "friend")
            .unwrap();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 500,
                chat_kind: ChatKind::Group,
                chat_title: None,
                message_id: 2,
                sender_id: Some(999),
                sender_name: None,
                sender_username: None,
                is_outgoing: false,
                text: ".hi \"Telegram World\" --loud".into(),
                reply_to_msg_id: None,
                timestamp: 0,
            })
            .await
            .unwrap();
        assert_eq!(dummy.hits.load(Ordering::Relaxed), 1);

        let calls = tg.calls.lock().unwrap().clone();
        let token = calls.iter().find_map(|c| match c {
            RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
            _ => None,
        });
        let token = token.expect("inline view should have been sent");
        let compiled = core
            .ui
            .prepare_inline_session_result(&token)
            .expect("prepared inline result");
        let btn_data = match &compiled.rows[0][0].action {
            CompiledButtonAction::CallbackData(d) => d.clone(),
            _ => panic!("expected callback data"),
        };
        assert!(btn_data.len() <= 64);

        core.dispatcher
            .dispatch_callback(CallbackEvent {
                session_id: String::new(),
                callback_id: "cb1".into(),
                payload: btn_data,
                user_id: 100,
                chat_id: Some(500),
                message_id: None,
                is_inline: true,
                inline_message_id: Some("imsg1".into()),
            })
            .await
            .unwrap();

        let calls = tg.calls.lock().unwrap();
        assert!(calls.iter().any(|c| matches!(
            c,
            RecordedTelegramCall::AnswerCallback { text: Some(t), .. } if t == "Poked!"
        )));
    }

    #[tokio::test]
    async fn ui_falls_back_to_styled_message_when_inline_unavailable() {
        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(false));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 10,
                inline_bot_username: Some("offline_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();

        let dummy = Arc::new(DummyMod {
            manifest: make_manifest(),
            hits: AtomicUsize::new(0),
        });
        core.registry
            .register_module(dummy, "builtin".into(), None, true)
            .await
            .unwrap();

        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 10,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 5,
                sender_id: Some(10),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".greet Fallback".into(),
                reply_to_msg_id: None,
                timestamp: 0,
            })
            .await
            .unwrap();

        let calls = tg.calls.lock().unwrap();
        assert!(calls.iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text.contains("Greeting") && text.contains("Fallback")
        )));
    }

    #[tokio::test]
    async fn capability_guard_and_targeted_tsec_rules_enforce_isolation() {
        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(false));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 1,
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();

        let dummy = Arc::new(DummyMod {
            manifest: make_manifest(),
            hits: AtomicUsize::new(0),
        });
        // Grant only Storage, denying Network.
        core.registry
            .register_module(
                dummy.clone(),
                "builtin".into(),
                Some(CapabilitySet::from_caps([Capability::Storage])),
                true,
            )
            .await
            .unwrap();

        let (_drv, host) = core.registry.module_handle("test.dummy").unwrap();
        let net_res = host
            .http_fetch(HttpRequest {
                method: "GET".into(),
                url: "https://example.com".into(),
                headers: Vec::new(),
                body: None,
                timeout_ms: None,
            })
            .await;
        assert!(matches!(
            net_res,
            Err(CoreError::MissingCapability {
                capability: Capability::Network,
                ..
            })
        ));

        // Grant user 555 targeted access for command `greet` in chat 777 only.
        core.security
            .set_targeted_rule("cmd:greet@chat:777:user:555", SecurityLevel::Public)
            .unwrap();
        let rule = SecurityRule {
            level: SecurityLevel::Owner,
            ..Default::default()
        };
        let allowed_msg = IncomingMessage {
            chat_id: 777,
            chat_kind: ChatKind::Group,
            chat_title: None,
            message_id: 1,
            sender_id: Some(555),
            sender_name: None,
            sender_username: None,
            is_outgoing: false,
            text: ".greet".into(),
            reply_to_msg_id: None,
            timestamp: 0,
        };
        assert!(
            core.security
                .check_command("test.dummy", "greet", &rule, &allowed_msg)
                .is_ok()
        );
        let other_chat = IncomingMessage {
            chat_id: 888,
            ..allowed_msg
        };
        assert!(
            core.security
                .check_command("test.dummy", "greet", &rule, &other_chat)
                .is_err()
        );
    }

    #[test]
    fn pipeline_parser_handles_prefixes_quotes_and_flags() {
        let prefixes = vec![">".to_string(), ".".to_string()];
        let mk = |text: &str| IncomingMessage {
            chat_id: 1,
            chat_kind: ChatKind::Private,
            chat_title: None,
            message_id: 1,
            sender_id: Some(1),
            sender_name: None,
            sender_username: None,
            is_outgoing: true,
            text: text.to_string(),
            reply_to_msg_id: None,
            timestamp: 1,
        };

        // Regular chat containing `|` must NOT be parsed as command pipeline.
        assert!(parse_pipeline(&prefixes, &mk("hello | world")).is_empty());

        // Prefixed multi-stage pipeline with quoted `|` inside arg.
        let stages = parse_pipeline(
            &prefixes,
            &mk(">echo \"a | b\" --simple | >grep -i \"a\" | wc -l"),
        );
        assert_eq!(stages.len(), 3);
        assert_eq!(stages[0].command, "echo");
        assert_eq!(stages[0].args, vec!["a | b"]);
        assert!(stages[0].piped);
        assert!(stages[0].is_simple_requested());

        assert_eq!(stages[1].command, "grep");
        assert_eq!(stages[1].prefix_used, ">");
        assert_eq!(stages[1].args, vec!["a"]);
        assert!(stages[1].has_flag("i"));
        assert!(stages[1].piped);

        assert_eq!(stages[2].command, "wc");
        assert_eq!(stages[2].prefix_used, ">");
        assert!(stages[2].has_flag("l"));
        assert!(!stages[2].piped);
    }

    #[test]
    fn ui_renderer_produces_valid_telegram_entities_across_all_themes() {
        let mut details = xiks_types::RichBuilder::new();
        details.kv("Prefixes", ">").kv("Inline Bot", "disabled");

        let mut form_body = xiks_types::RichBuilder::new();
        form_body
            .kv("ID", "core.sys")
            .italic("Описание")
            .newline()
            .newline();

        let views = vec![
            UiView::Card(xiks_types::CardView {
                title: "Xiks v0.1.0".into(),
                status: xiks_types::CardStatus::Info,
                description: Some(RichText::plain("Описание\n\n")),
                fields: vec![xiks_types::CardField {
                    label: "Theme".into(),
                    value: "aurora".into(),
                    code: true,
                }],
                collapsible_details: Some(details.build()),
                rows: Vec::new(),
            }),
            UiView::Form(xiks_types::FormView {
                title: "⚡ System".into(),
                subtitle: Some("Активен".into()),
                body: form_body.build(),
                rows: Vec::new(),
                footer: None,
            }),
            UiView::PagedList(xiks_types::PagedListView {
                title: "Каталог".into(),
                header: Some(RichText::plain("Заголовок\n")),
                items: vec![xiks_types::ListEntry {
                    title: "core.sys".into(),
                    subtitle: Some("системный".into()),
                    badge: Some("⚡".into()),
                    button: None,
                }],
                page: 0,
                per_page: 5,
                extra_rows: Vec::new(),
                columns: 2,
            }),
        ];

        for theme in xiks_types::ThemeSpec::presets() {
            for view in &views {
                let (rendered, _) = render_with_theme(&theme, "ru", view);
                assert_eq!(
                    rendered.text,
                    rendered.text.trim(),
                    "untrimmed text in theme {}",
                    theme.id
                );
                let max_u16 = rendered.utf16_len();
                let mut valid_bounds = vec![false; (max_u16 as usize) + 1];
                valid_bounds[0] = true;
                let mut cur = 0usize;
                for ch in rendered.text.chars() {
                    cur += ch.len_utf16();
                    valid_bounds[cur] = true;
                }
                for ent in &rendered.entities {
                    assert!(ent.offset >= 0);
                    assert!(ent.length > 0);
                    let end = ent.offset + ent.length;
                    assert!(
                        end <= max_u16,
                        "entity out of bounds in theme {}: {:?} > {}",
                        theme.id,
                        ent,
                        max_u16
                    );
                    assert!(valid_bounds[ent.offset as usize]);
                    assert!(valid_bounds[end as usize]);
                }
            }
        }
    }

    #[tokio::test]
    async fn close_button_deletes_inline_message_and_falls_back_when_orphan() {
        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 10,
                inline_bot_username: Some("xiks_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();

        // 1. Inline menu sent via SendInlineBotResult has chat_id + message_id recorded:
        //    clicking Close must delete that message instead of editing to "Меню закрыто".
        let card = UiView::Card(xiks_types::CardView {
            title: "Test Menu".into(),
            status: xiks_types::CardStatus::Info,
            description: Some(RichText::plain("Body")),
            fields: Vec::new(),
            collapsible_details: None,
            rows: vec![vec![UiButton::builtin(
                "✖️ Закрыть",
                xiks_types::BuiltinAction::Close,
            )]],
        });
        core.ui
            .send_view("test.mod", 10, 500, None, None, card)
            .await
            .unwrap();

        let token = tg
            .calls
            .lock()
            .unwrap()
            .iter()
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .expect("expected inline UI send");
        let compiled = core.ui.prepare_inline_session_result(&token).unwrap();
        let close_payload = match &compiled.rows[0][0].action {
            CompiledButtonAction::CallbackData(d) => d.clone(),
            _ => panic!("expected callback data"),
        };

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_callback(CallbackEvent {
                session_id: String::new(),
                callback_id: "cb_del".into(),
                payload: close_payload,
                user_id: 10,
                chat_id: None,
                message_id: None,
                is_inline: true,
                inline_message_id: Some("im_sent_1".into()),
            })
            .await
            .unwrap();
        {
            let recent = &tg.calls.lock().unwrap()[mark..];
            assert!(recent.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::Delete { chat_id: 500, message_ids } if !message_ids.is_empty()
            )));
            assert!(
                !recent
                    .iter()
                    .any(|c| matches!(c, RecordedTelegramCall::EditInline { .. }))
            );
        }

        // 2. Pure inline query item (no chat_id / message_id) still degrades gracefully.
        let compiled_iq = core.ui.compile_inline_results(
            "test.mod",
            10,
            &[xiks_types::InlineResultItem {
                id: "orphan".into(),
                title: "Orphan".into(),
                description: None,
                thumb_url: None,
                content: RichText::plain("Inline"),
                rows: vec![vec![UiButton::builtin(
                    "✖️ Закрыть",
                    xiks_types::BuiltinAction::Close,
                )]],
            }],
        );
        let orphan_close = match &compiled_iq[0].rows[0][0].action {
            CompiledButtonAction::CallbackData(d) => d.clone(),
            _ => panic!("expected callback data"),
        };
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_callback(CallbackEvent {
                session_id: String::new(),
                callback_id: "cb_orphan".into(),
                payload: orphan_close,
                user_id: 10,
                chat_id: None,
                message_id: None,
                is_inline: true,
                inline_message_id: Some("im_orphan_1".into()),
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::EditInline { text, rows: 0, .. } if text.contains("Меню закрыто")
        )));
    }

    #[tokio::test]
    async fn terminal_input_capture_and_live_ui_binding_work_end_to_end() {
        #[derive(serde::Deserialize)]
        struct CbData {
            id: String,
            payload: String,
        }

        struct LiveTermStub {
            manifest: ModuleManifest,
            ticks: Arc<std::sync::Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl ModuleDriver for LiveTermStub {
            fn manifest(&self) -> &ModuleManifest {
                &self.manifest
            }

            async fn on_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
                let shell = if cfg!(windows) { "cmd.exe" } else { "sh" };
                let snap = host.term_spawn(TermSpawnOptions {
                    shell: Some(shell.into()),
                    ..Default::default()
                })?;
                let ui_sid = host
                    .emit_view(
                        inv,
                        UiView::Card(xiks_types::CardView {
                            title: snap.id.clone(),
                            status: xiks_types::CardStatus::Warning,
                            description: Some(RichText::plain(snap.screen)),
                            fields: Vec::new(),
                            collapsible_details: None,
                            rows: vec![vec![UiButton::callback("stdin", "arm", &snap.id)]],
                        }),
                    )
                    .await?;
                host.term_bind_ui(&snap.id, ui_sid)?;
                Ok(())
            }

            async fn on_tick(&self, host: &HostBridge, loop_name: &str) -> Result<()> {
                self.ticks.lock().unwrap().push(loop_name.to_string());
                if let Some(tid) = loop_name.strip_prefix("term:") {
                    let _ = host.term_snapshot(tid, None)?;
                }
                Ok(())
            }

            async fn on_callback(&self, host: &HostBridge, cb: &CallbackEvent) -> Result<()> {
                let parsed: CbData = serde_json::from_str(&cb.payload)?;
                match parsed.id.as_str() {
                    "arm" => {
                        host.ui_capture_input(
                            cb.chat_id.unwrap_or(50),
                            cb.user_id,
                            &cb.session_id,
                            &format!("tin:{}", parsed.payload),
                            true,
                        )?;
                    }
                    other if other.starts_with("tin:") => {
                        let tid = &other[4..];
                        let mut line = parsed.payload;
                        line.push('\r');
                        host.term_write(tid, line.as_bytes())?;
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        let mut manifest = ModuleManifest::new("test.live_term", "LiveTerm", "0.1.0");
        manifest.capabilities = CapabilitySet::from_caps([
            Capability::HostControl,
            Capability::InlineUi,
            Capability::TelegramMutate,
            Capability::TelegramSend,
        ]);
        manifest.commands = vec![CommandSpec::new("sh", "Run")];
        let ticks = Arc::new(std::sync::Mutex::new(Vec::new()));

        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 1,
                inline_bot_username: Some("xiks_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();
        core.registry
            .register_module(
                Arc::new(LiveTermStub {
                    manifest,
                    ticks: Arc::clone(&ticks),
                }),
                "builtin".into(),
                None,
                true,
            )
            .await
            .unwrap();

        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 50,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 1,
                sender_id: Some(1),
                sender_name: Some("Owner".into()),
                sender_username: None,
                is_outgoing: true,
                text: ".sh".into(),
                reply_to_msg_id: None,
                timestamp: 1,
            })
            .await
            .unwrap();

        let token = tg
            .calls
            .lock()
            .unwrap()
            .iter()
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .expect("expected terminal inline session");
        let compiled = core.ui.prepare_inline_session_result(&token).unwrap();
        let arm_payload = match &compiled.rows[0][0].action {
            CompiledButtonAction::CallbackData(d) => d.clone(),
            _ => panic!("expected callback data"),
        };

        core.dispatcher
            .dispatch_callback(CallbackEvent {
                session_id: String::new(),
                callback_id: "cb_arm".into(),
                payload: arm_payload,
                user_id: 1,
                chat_id: Some(50),
                message_id: None,
                is_inline: true,
                inline_message_id: Some("im_term".into()),
            })
            .await
            .unwrap();
        assert!(core.ui.has_pending_prompt(50, 1, "test.live_term"));

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 50,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 77,
                sender_id: Some(1),
                sender_name: Some("Owner".into()),
                sender_username: None,
                is_outgoing: true,
                text: "echo CAPTURED_STDIN_OK".into(),
                reply_to_msg_id: None,
                timestamp: 2,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Delete { chat_id: 50, message_ids } if message_ids.contains(&77)
        )));

        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        let snaps = core.terminal.list("test.live_term");
        assert_eq!(snaps.len(), 1);
        let updated = core
            .terminal
            .snapshot("test.live_term", &snaps[0].id, None)
            .unwrap();
        assert!(
            updated.screen.contains("CAPTURED_STDIN_OK"),
            "screen was: {:?}",
            updated.screen
        );
        assert!(
            !ticks.lock().unwrap().is_empty(),
            "expected term_bind_ui to emit on_tick updates"
        );

        core.terminal.cleanup_module("test.live_term");
    }
}
