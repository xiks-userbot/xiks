pub mod core_backup;
pub mod core_config;
pub mod core_help;
pub mod core_loader;
pub mod core_pkg;
pub mod core_security;
pub mod core_sys;
pub mod install_progress;

pub use core_backup::CoreBackupModule;
pub use core_config::CoreConfigModule;
pub use core_help::CoreHelpModule;
pub use core_loader::CoreLoaderModule;
pub use core_pkg::CorePkgModule;
pub use core_security::CoreSecurityModule;
pub use core_sys::CoreSysModule;

use std::sync::Arc;
use xiks_core::{ModuleDriver, ModuleRegistry, Result};

/// Register all built-in Xiks core modules into `registry`.
pub async fn register_builtin_modules(registry: &ModuleRegistry) -> Result<()> {
    let builtins: Vec<Arc<dyn ModuleDriver>> = vec![
        Arc::new(CoreSysModule::new()),
        Arc::new(CoreHelpModule::new()),
        Arc::new(CoreConfigModule::new()),
        Arc::new(CoreLoaderModule::new()),
        Arc::new(CorePkgModule::new()),
        Arc::new(CoreSecurityModule::new()),
        Arc::new(CoreBackupModule::new()),
    ];
    for driver in builtins {
        registry
            .register_module(driver, "builtin".into(), None, true)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Arc;
    use xiks_core::{
        CompiledButtonAction, MemoryTelegramGateway, RecordedTelegramCall, Storage, XiksCore,
    };
    use xiks_types::{
        CallbackEvent, ChatKind, ConfigField, ConfigSchema, ConfigValue, CoreInfo, IncomingMessage,
        ModuleManifest, Validator,
    };

    struct SampleConfigMod {
        manifest: ModuleManifest,
    }

    #[async_trait]
    impl ModuleDriver for SampleConfigMod {
        fn manifest(&self) -> &ModuleManifest {
            &self.manifest
        }
    }

    fn make_sample_mod() -> Arc<SampleConfigMod> {
        let mut m = ModuleManifest::new("sample.mod", "Sample", "0.1.0");
        m.config_schema = ConfigSchema::new(vec![
            ConfigField::new("enabled", ConfigValue::Bool(false), "Feature toggle")
                .with_validator(Validator::Boolean),
            ConfigField::new("mode", ConfigValue::String("fast".into()), "Mode").with_validator(
                Validator::Choice {
                    options: vec!["fast".into(), "fancy".into()],
                },
            ),
        ]);
        Arc::new(SampleConfigMod { manifest: m })
    }

    #[tokio::test]
    async fn help_cfg_and_theme_work_end_to_end() {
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

        register_builtin_modules(&core.registry).await.unwrap();
        core.registry
            .register_module(make_sample_mod(), "builtin".into(), None, true)
            .await
            .unwrap();

        // 1. Run `.help` -> renders PagedListView of modules.
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 10,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".help".into(),
                reply_to_msg_id: None,
                timestamp: 1,
            })
            .await
            .unwrap();

        // 2. Run `.cfg sample enabled` -> opens Config Studio field editor with Toggle button.
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 11,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".cfg sample enabled".into(),
                reply_to_msg_id: None,
                timestamp: 2,
            })
            .await
            .unwrap();

        let cfg_token = {
            let calls = tg.calls.lock().unwrap();
            calls
                .iter()
                .rev()
                .find_map(|c| match c {
                    RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                    _ => None,
                })
                .expect("expected inline .cfg view")
        };

        let compiled = core.ui.prepare_inline_session_result(&cfg_token).unwrap();
        let toggle_data = match &compiled.rows[0][0].action {
            CompiledButtonAction::CallbackData(d) => d.clone(),
            _ => panic!("expected toggle callback button"),
        };

        // 3. Click Toggle -> updates config value from false to true.
        core.dispatcher
            .dispatch_callback(CallbackEvent {
                session_id: String::new(),
                callback_id: "cb_toggle".into(),
                payload: toggle_data,
                user_id: 1,
                chat_id: Some(1),
                message_id: None,
                is_inline: true,
                inline_message_id: Some("im_cfg".into()),
            })
            .await
            .unwrap();

        assert_eq!(
            core.config.get("sample.mod", "enabled").unwrap(),
            Some(ConfigValue::Bool(true))
        );

        // 4. Switch theme via `.theme cyberpunk`.
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 12,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".theme cyberpunk".into(),
                reply_to_msg_id: None,
                timestamp: 3,
            })
            .await
            .unwrap();

        assert_eq!(core.config.core_info().theme_id, "cyberpunk");
    }

    #[tokio::test]
    async fn dynamic_command_prefixes_work_via_prefix_cmd_cfg_ui_and_persist() {
        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage.clone(),
            CoreInfo {
                owner_id: 1,
                inline_bot_username: Some("xiks_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();

        register_builtin_modules(&core.registry).await.unwrap();

        // 1. Change prefix via `.prefix ! ,`
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 1,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".prefix ! ,".into(),
                reply_to_msg_id: None,
                timestamp: 1,
            })
            .await
            .unwrap();
        assert_eq!(core.config.core_info().prefixes, vec!["!", ","]);

        // Old `.ping` must not trigger anymore; `!ping` and `,ping` must trigger.
        let before_calls = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 2,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".ping".into(),
                reply_to_msg_id: None,
                timestamp: 2,
            })
            .await
            .unwrap();
        assert_eq!(tg.calls.lock().unwrap().len(), before_calls);

        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 3,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ",ping".into(),
                reply_to_msg_id: None,
                timestamp: 3,
            })
            .await
            .unwrap();
        let ping_token = tg
            .calls
            .lock()
            .unwrap()
            .iter()
            .skip(before_calls)
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .expect("expected companion UI for ,ping");
        assert!(
            core.ui
                .prepare_inline_session_result(&ping_token)
                .unwrap()
                .content
                .text
                .contains("Pong")
        );

        let before_simple = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 30,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ",ping --simple".into(),
                reply_to_msg_id: None,
                timestamp: 3,
            })
            .await
            .unwrap();
        assert!(
            tg.calls
                .lock()
                .unwrap()
                .iter()
                .skip(before_simple)
                .any(|c| matches!(
                    c,
                    RecordedTelegramCall::Edit { text, .. } if text.contains("Pong")
                ))
        );

        // 2. Add a prefix via `!prefix add >>` and test interactive `.cfg` PromptConfig edit.
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 4,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: "!prefix add >>".into(),
                reply_to_msg_id: None,
                timestamp: 4,
            })
            .await
            .unwrap();
        assert_eq!(core.config.core_info().prefixes, vec!["!", ",", ">>"]);

        // 3. Edit prefixes via `>>cfg core prefixes ?` -> `PromptConfig` flow or direct `>>cfg`.
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 5,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ">>cfg core prefixes ?".into(),
                reply_to_msg_id: None,
                timestamp: 5,
            })
            .await
            .unwrap();
        let cfg_token = tg
            .calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .expect("expected inline editor for core.config prefixes");
        let compiled = core.ui.prepare_inline_session_result(&cfg_token).unwrap();
        let prompt_btn = match &compiled.rows[0][0].action {
            CompiledButtonAction::CallbackData(d) => d.clone(),
            _ => panic!("expected prompt callback"),
        };
        core.dispatcher
            .dispatch_callback(CallbackEvent {
                session_id: String::new(),
                callback_id: "cb_prompt".into(),
                payload: prompt_btn,
                user_id: 1,
                chat_id: Some(1),
                message_id: None,
                is_inline: true,
                inline_message_id: Some("im_prefix".into()),
            })
            .await
            .unwrap();

        // User sends new prefixes via chat prompt reply.
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 6,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: "~ /".into(),
                reply_to_msg_id: None,
                timestamp: 6,
            })
            .await
            .unwrap();
        assert_eq!(core.config.core_info().prefixes, vec!["~", "/"]);

        // 4. Verify persistence in SQLite (both core_settings and KV store survive reboot).
        let rebooted = XiksCore::boot(storage, CoreInfo::default(), tg).unwrap();
        assert_eq!(rebooted.config.core_info().prefixes, vec!["~", "/"]);
    }

    #[tokio::test]
    async fn ui_routing_simple_flag_help_and_shell_pipelines_work_end_to_end() {
        // Case A: Companion Bot IS available (`inline_bot_username = Some(...)`).
        let storage_with_bot = Storage::open_in_memory().unwrap();
        let tg_with_bot = Arc::new(MemoryTelegramGateway::new(true));
        let core_bot = XiksCore::boot(
            storage_with_bot,
            CoreInfo {
                owner_id: 1,
                prefixes: vec![">".into()],
                inline_bot_username: Some("xiks_companion_bot".into()),
                ..Default::default()
            },
            tg_with_bot.clone(),
        )
        .unwrap();
        register_builtin_modules(&core_bot.registry).await.unwrap();

        let mk_msg = |id: i32, text: &str| IncomingMessage {
            chat_id: 100,
            chat_kind: ChatKind::Private,
            chat_title: None,
            message_id: id,
            sender_id: Some(1),
            sender_name: None,
            sender_username: None,
            is_outgoing: true,
            text: text.into(),
            reply_to_msg_id: None,
            timestamp: id as i64,
        };

        // 1. Companion available & NO `--simple` -> sends interactive inline UI.
        core_bot
            .dispatcher
            .dispatch_message(mk_msg(1, ">mods"))
            .await
            .unwrap();
        {
            let calls = tg_with_bot.calls.lock().unwrap();
            assert!(
                calls
                    .iter()
                    .any(|c| matches!(c, RecordedTelegramCall::SendInline { .. })),
                "companion present without --simple must send inline UI"
            );
        }

        // 2. Companion available & `--simple` passed -> renders clean unpaginated text (no SendInline).
        let mark = tg_with_bot.calls.lock().unwrap().len();
        core_bot
            .dispatcher
            .dispatch_message(mk_msg(2, ">mods --simple"))
            .await
            .unwrap();
        {
            let calls = tg_with_bot.calls.lock().unwrap();
            let recent = &calls[mark..];
            assert!(
                !recent
                    .iter()
                    .any(|c| matches!(c, RecordedTelegramCall::SendInline { .. })),
                "--simple must suppress inline UI"
            );
            assert!(recent.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::Edit { text, .. }
                    if text.contains("core.loader") && !text.contains("Стр. 1/")
            )));
        }

        // 3. Universal `--help` with companion -> inline UI; `--help -s` -> plain text help with usage & flags.
        let mark = tg_with_bot.calls.lock().unwrap().len();
        core_bot
            .dispatcher
            .dispatch_message(mk_msg(3, ">cfg --help"))
            .await
            .unwrap();
        let help_token = tg_with_bot
            .calls
            .lock()
            .unwrap()
            .iter()
            .skip(mark)
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .expect(">cfg --help should send inline UI when companion connected");
        assert!(
            core_bot
                .ui
                .prepare_inline_session_result(&help_token)
                .unwrap()
                .content
                .text
                .contains("cfg")
        );

        let mark = tg_with_bot.calls.lock().unwrap().len();
        core_bot
            .dispatcher
            .dispatch_message(mk_msg(4, ">cfg -h -s"))
            .await
            .unwrap();
        {
            let calls = tg_with_bot.calls.lock().unwrap();
            let recent = &calls[mark..];
            assert!(
                !recent
                    .iter()
                    .any(|c| matches!(c, RecordedTelegramCall::SendInline { .. }))
            );
            assert!(recent.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::Edit { text, .. }
                    if text.contains("Использование:") && text.contains("--simple") && text.contains("[module]")
            )));
        }

        // 4. Register test-only pipe sink/transform module to verify virtual stdin/stdout pipelines in core.
        struct TestPipeMod {
            manifest: ModuleManifest,
        }
        #[async_trait]
        impl ModuleDriver for TestPipeMod {
            fn manifest(&self) -> &ModuleManifest {
                &self.manifest
            }
            async fn on_command(
                &self,
                host: &xiks_core::HostBridge,
                inv: &xiks_types::CommandInvocation,
            ) -> Result<()> {
                match inv.command.as_str() {
                    "tfilter" => {
                        let needle = inv.args.first().map(String::as_str).unwrap_or("");
                        let out = inv
                            .stdin_text()
                            .unwrap_or_default()
                            .lines()
                            .filter(|l| l.contains(needle))
                            .collect::<Vec<_>>()
                            .join("\n");
                        host.write_stdout_text(out);
                    }
                    "tupper" => {
                        host.write_stdout_text(inv.input_or_raw_args().to_uppercase());
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let mut pipe_m = ModuleManifest::new("test.pipe", "Test Pipe", "0.1.0");
        pipe_m.commands = vec![
            xiks_types::CommandSpec::new("tfilter", "Test filter"),
            xiks_types::CommandSpec::new("tupper", "Test uppercase"),
        ];
        core_bot
            .registry
            .register_module(
                Arc::new(TestPipeMod { manifest: pipe_m }),
                "builtin".into(),
                None,
                true,
            )
            .await
            .unwrap();

        // Pipeline `>mods | >tfilter core.loader | tupper` produces only ONE final Telegram edit.
        let mark = tg_with_bot.calls.lock().unwrap().len();
        core_bot
            .dispatcher
            .dispatch_message(mk_msg(5, ">mods | >tfilter core.loader | tupper"))
            .await
            .unwrap();
        {
            let calls = tg_with_bot.calls.lock().unwrap();
            let recent = &calls[mark..];
            assert_eq!(
                recent.len(),
                1,
                "pipeline must produce only one final Telegram edit"
            );
            assert!(matches!(
                &recent[0],
                RecordedTelegramCall::Edit { text, .. } if text.contains("CORE.LOADER") && !text.contains("CORE.SYS")
            ));
        }

        // Pipe `--help` output into test filter:
        let mark = tg_with_bot.calls.lock().unwrap().len();
        core_bot
            .dispatcher
            .dispatch_message(mk_msg(6, ">mods --help | >tfilter simple"))
            .await
            .unwrap();
        {
            let calls = tg_with_bot.calls.lock().unwrap();
            let recent = &calls[mark..];
            assert_eq!(recent.len(), 1);
            assert!(matches!(
                &recent[0],
                RecordedTelegramCall::Edit { text, .. } if text.contains("--simple")
            ));
        }

        // Case B: Companion Bot is NOT connected (`inline_bot_username = None`) -> all commands emit text.
        let storage_no_bot = Storage::open_in_memory().unwrap();
        let tg_no_bot = Arc::new(MemoryTelegramGateway::new(true));
        let core_plain = XiksCore::boot(
            storage_no_bot,
            CoreInfo {
                owner_id: 1,
                prefixes: vec![">".into()],
                inline_bot_username: None,
                ..Default::default()
            },
            tg_no_bot.clone(),
        )
        .unwrap();
        register_builtin_modules(&core_plain.registry)
            .await
            .unwrap();

        core_plain
            .dispatcher
            .dispatch_message(mk_msg(1, ">help"))
            .await
            .unwrap();
        {
            let calls = tg_no_bot.calls.lock().unwrap();
            assert!(
                !calls
                    .iter()
                    .any(|c| matches!(c, RecordedTelegramCall::SendInline { .. }))
            );
            assert!(calls.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::Edit { text, .. } if text.contains("Plugin Loader")
            )));
        }
    }

    #[tokio::test]
    async fn ui_access_policy_config_controls_who_can_touch_ui() {
        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage.clone(),
            CoreInfo {
                owner_id: 1,
                inline_bot_username: Some("xiks_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();
        register_builtin_modules(&core.registry).await.unwrap();

        // Register a Sudo-accessible interactive module so Sudo user 20 can also invoke a UI session.
        struct InteractiveMod(ModuleManifest);
        #[async_trait]
        impl ModuleDriver for InteractiveMod {
            fn manifest(&self) -> &ModuleManifest {
                &self.0
            }
            async fn on_command(
                &self,
                host: &xiks_core::HostBridge,
                inv: &xiks_types::CommandInvocation,
            ) -> Result<()> {
                let view = xiks_types::UiView::Form(xiks_types::FormView {
                    title: "Test UI".into(),
                    subtitle: None,
                    body: xiks_types::RichText::plain("Tap me"),
                    rows: vec![vec![xiks_types::UiButton::callback("Ping", "ping", "1")]],
                    footer: None,
                });
                host.emit_view(inv, view).await?;
                Ok(())
            }
            async fn on_callback(
                &self,
                host: &xiks_core::HostBridge,
                cb: &CallbackEvent,
            ) -> Result<()> {
                host.ui_answer_callback(&cb.callback_id, Some("OK!"), false)
                    .await
            }
        }
        let mut im = ModuleManifest::new("test.ui_acl", "UiAcl", "0.1.0");
        im.capabilities = xiks_types::CapabilitySet::from_caps([xiks_types::Capability::InlineUi]);
        im.commands
            .push(xiks_types::CommandSpec::new("tap", "Tap UI").with_security(
                xiks_types::SecurityRule {
                    level: xiks_types::SecurityLevel::Sudo,
                    ..Default::default()
                },
            ));
        core.registry
            .register_module(Arc::new(InteractiveMod(im)), "builtin".into(), None, true)
            .await
            .unwrap();

        core.security
            .set_user_level(20, xiks_types::SecurityLevel::Sudo, "helper")
            .unwrap();

        // Open a UI session created by owner (id 1).
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Group,
                chat_title: None,
                message_id: 10,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".tap".into(),
                reply_to_msg_id: None,
                timestamp: 1,
            })
            .await
            .unwrap();
        let tap_token = tg
            .calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .unwrap();
        let owner_btn = match &core
            .ui
            .prepare_inline_session_result(&tap_token)
            .unwrap()
            .rows[0][0]
            .action
        {
            CompiledButtonAction::CallbackData(d) => d.clone(),
            _ => panic!("expected callback"),
        };

        let click_as = |uid: i64, btn: &str| CallbackEvent {
            session_id: String::new(),
            callback_id: format!("cb_{uid}"),
            payload: btn.to_string(),
            user_id: uid,
            chat_id: Some(1),
            message_id: None,
            is_inline: true,
            inline_message_id: Some("im".into()),
        };

        // 1. Default (`sudo`): Sudo (20) allowed, stranger (99) denied with alert.
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_callback(click_as(20, &owner_btn))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::AnswerCallback { text: Some(t), alert: false, .. } if t == "OK!"
        )));

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_callback(click_as(99, &owner_btn))
            .await
            .unwrap();
        assert!(
            tg.calls.lock().unwrap()[mark..]
                .iter()
                .any(|c| matches!(c, RecordedTelegramCall::AnswerCallback { alert: true, .. }))
        );

        // 2. Switch via `.cfg core ui_access owner`: now even Sudo (20) is denied!
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 999,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 11,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".cfg core ui_access owner".into(),
                reply_to_msg_id: None,
                timestamp: 2,
            })
            .await
            .unwrap();
        assert_eq!(
            core.config.core_info().ui_access,
            xiks_types::UiAccessPolicy::Owner
        );

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_callback(click_as(20, &owner_btn))
            .await
            .unwrap();
        assert!(
            tg.calls.lock().unwrap()[mark..]
                .iter()
                .any(|c| matches!(c, RecordedTelegramCall::AnswerCallback { alert: true, .. }))
        );

        // 3. Switch via `.cfg core ui_access caller`: caller (20) can touch their own UI, not owner's UI.
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 999,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 12,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".cfg core ui_access caller".into(),
                reply_to_msg_id: None,
                timestamp: 3,
            })
            .await
            .unwrap();
        // Owner's session still denies user 20:
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_callback(click_as(20, &owner_btn))
            .await
            .unwrap();
        assert!(
            tg.calls.lock().unwrap()[mark..]
                .iter()
                .any(|c| matches!(c, RecordedTelegramCall::AnswerCallback { alert: true, .. }))
        );
        // User 20 invokes `.tap` in chat 2 -> user 20 can click their own menu!
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 2,
                chat_kind: ChatKind::Group,
                chat_title: None,
                message_id: 13,
                sender_id: Some(20),
                sender_name: None,
                sender_username: None,
                is_outgoing: false,
                text: ".tap".into(),
                reply_to_msg_id: None,
                timestamp: 4,
            })
            .await
            .unwrap();
        let sudo_token = tg
            .calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .unwrap();
        let sudo_btn = match &core
            .ui
            .prepare_inline_session_result(&sudo_token)
            .unwrap()
            .rows[0][0]
            .action
        {
            CompiledButtonAction::CallbackData(d) => d.clone(),
            _ => panic!("expected callback"),
        };
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_callback(click_as(20, &sudo_btn))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::AnswerCallback { text: Some(t), alert: false, .. } if t == "OK!"
        )));

        // 4. Switch to `public` by clicking the Choice button inside `.cfg core ui_access` UI, and verify persistence!
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 999,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 14,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".cfg core ui_access".into(),
                reply_to_msg_id: None,
                timestamp: 5,
            })
            .await
            .unwrap();
        let cfg_token = tg
            .calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .unwrap();
        let cfg_view = core.ui.prepare_inline_session_result(&cfg_token).unwrap();
        // Option index 5 in `UiAccessPolicy::options()` is `"public"` (row 1, col 2).
        let public_btn = cfg_view
            .rows
            .iter()
            .flatten()
            .find(|b| b.text.trim().ends_with("public"))
            .and_then(|b| match &b.action {
                CompiledButtonAction::CallbackData(d) => Some(d.clone()),
                _ => None,
            })
            .expect("expected 'public' choice button in .cfg core ui_access");
        core.dispatcher
            .dispatch_callback(click_as(1, &public_btn))
            .await
            .unwrap();
        assert_eq!(
            core.config.core_info().ui_access,
            xiks_types::UiAccessPolicy::Public
        );

        // Stranger (99) can now interact with UI!
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_callback(click_as(99, &owner_btn))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::AnswerCallback { text: Some(t), alert: false, .. } if t == "OK!"
        )));

        // Survives SQLite reboot!
        let rebooted = XiksCore::boot(storage, CoreInfo::default(), tg).unwrap();
        assert_eq!(
            rebooted.config.core_info().ui_access,
            xiks_types::UiAccessPolicy::Public
        );
    }

    struct MockDynamicLoader;

    struct LoadedDummyMod {
        manifest: ModuleManifest,
        payload_tag: String,
    }

    #[async_trait]
    impl ModuleDriver for LoadedDummyMod {
        fn manifest(&self) -> &ModuleManifest {
            &self.manifest
        }

        async fn on_command(
            &self,
            host: &xiks_core::HostBridge,
            inv: &xiks_types::CommandInvocation,
        ) -> Result<()> {
            host.write_stdout_text(&self.payload_tag);
            host.telegram_answer(
                &inv.message,
                &xiks_types::RichText::plain(&self.payload_tag),
                Default::default(),
            )
            .await?;
            Ok(())
        }
    }

    #[async_trait]
    impl xiks_core::DynamicModuleLoader for MockDynamicLoader {
        fn supports_location(&self, location: &str) -> bool {
            let lower = location.to_ascii_lowercase();
            lower.ends_with(".wasm") || lower.ends_with(".py")
        }

        async fn load_from_location(&self, location: &str) -> Result<Arc<dyn ModuleDriver>> {
            let bytes = std::fs::read(location)?;
            if location.to_ascii_lowercase().ends_with(".wasm")
                && !xiks_core::module_source::is_wasm_magic(&bytes)
            {
                return Err(xiks_core::CoreError::Plugin {
                    module_id: location.into(),
                    message: "invalid wasm magic".into(),
                });
            }
            let text = String::from_utf8_lossy(&bytes);
            // Parse tag after "\0asm\x01\0\0\0" or full text for test assertions.
            let payload_tag = bytes
                .get(8..)
                .and_then(|s| std::str::from_utf8(s).ok())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| text.to_string());

            let stem = std::path::Path::new(location)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("dummy");
            let mut m = ModuleManifest::new(format!("wasm.{stem}"), stem, "1.0.0");
            m.source_kind = xiks_types::ModuleSourceKind::Wasm;
            m.capabilities = xiks_types::CapabilitySet::from_caps([
                xiks_types::Capability::TelegramSend,
                xiks_types::Capability::TelegramMutate,
            ]);
            m.commands = vec![xiks_types::CommandSpec::new(
                stem.to_string(),
                "Loaded dynamic test module",
            )];
            Ok(Arc::new(LoadedDummyMod {
                manifest: m,
                payload_tag,
            }))
        }
    }

    #[tokio::test]
    async fn loadmod_reply_attachment_and_force_replace() {
        let base = std::env::temp_dir().join(format!(
            "xiks_loadmod_reply_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let plugins_dir = base.join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();

        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(false));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 1,
                plugins_dir: plugins_dir.to_string_lossy().to_string(),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();
        core.registry.register_loader(Arc::new(MockDynamicLoader));
        register_builtin_modules(&core.registry).await.unwrap();

        // Seed a .wasm attachment in message 50.
        let mut wasm_v1 = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        wasm_v1.extend_from_slice(b"v1-ok");
        tg.seed_media(
            1,
            50,
            xiks_types::DownloadedMedia {
                file_name: Some("chat_widget.wasm".into()),
                mime_type: Some("application/wasm".into()),
                bytes: wasm_v1,
            },
        );

        // Dispatch `.loadmod` as reply to message 50.
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 55,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".loadmod".into(),
                reply_to_msg_id: Some(50),
                timestamp: 1,
            })
            .await
            .unwrap();

        assert!(plugins_dir.join("chat_widget.wasm").is_file());
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 56,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".chat_widget".into(),
                reply_to_msg_id: None,
                timestamp: 2,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text == "v1-ok"
        )));

        // Seed v2 on message 57: without `-f` should fail with helpful message; with `-f` should replace!
        let mut wasm_v2 = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        wasm_v2.extend_from_slice(b"v2-upgraded");
        tg.seed_media(
            1,
            57,
            xiks_types::DownloadedMedia {
                file_name: Some("chat_widget.wasm".into()),
                mime_type: Some("application/wasm".into()),
                bytes: wasm_v2,
            },
        );
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 58,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".loadmod".into(),
                reply_to_msg_id: Some(57),
                timestamp: 3,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text.contains("-f") || text.contains("существует")
        )));

        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 59,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".loadmod -f".into(),
                reply_to_msg_id: Some(57),
                timestamp: 4,
            })
            .await
            .unwrap();

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 60,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".chat_widget".into(),
                reply_to_msg_id: None,
                timestamp: 5,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text == "v2-upgraded"
        )));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn pkg_and_repo_workflow_with_sha256_and_github_parsers() {
        // 1. Unit-test GitHub slug/URL & Git Trees API / Hikka full.txt parsers.
        let gh = core_pkg::parse_github_spec("hikariatama/Hikka@master").unwrap();
        assert_eq!(gh.owner, "hikariatama");
        assert_eq!(gh.repo, "Hikka");
        assert_eq!(gh.branch.as_deref(), Some("master"));

        let gh_url =
            core_pkg::parse_github_spec("https://github.com/org/xiks-mods/tree/dev").unwrap();
        assert_eq!(gh_url.owner, "org");
        assert_eq!(gh_url.repo, "xiks-mods");
        assert_eq!(gh_url.branch.as_deref(), Some("dev"));

        let tree_json = br#"{
            "tree": [
                {"path": "weather.py", "type": "blob"},
                {"path": "plugins/fastping.wasm", "type": "blob"},
                {"path": "tests/test_weather.py", "type": "blob"},
                {"path": "__init__.py", "type": "blob"}
            ]
        }"#;
        let gh_pkgs = core_pkg::parse_github_tree_json("org", "mods", "main", tree_json).unwrap();
        assert_eq!(gh_pkgs.len(), 2);
        assert_eq!(gh_pkgs[0].id, "weather");
        assert_eq!(gh_pkgs[1].id, "fastping");
        assert_eq!(gh_pkgs[1].kind, "wasm");
        assert_eq!(
            gh_pkgs[1].file.as_deref(),
            Some("https://raw.githubusercontent.com/org/mods/main/plugins/fastping.wasm")
        );

        let full_pkgs = core_pkg::parse_hikka_full_txt(
            "# comment\nnotes.py\nsub/calc.py\n",
            Some("https://example.com/repo"),
            None,
        );
        assert_eq!(full_pkgs.len(), 2);
        assert_eq!(
            full_pkgs[1].file.as_deref(),
            Some("https://example.com/repo/sub/calc.py")
        );

        // 2. End-to-end local JSON repo -> `.repo add` -> `.pkg list | ...` -> UI install -> `.pkg update` -> `.pkg remove`.
        let base = std::env::temp_dir().join(format!(
            "xiks_pkg_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo_dir = base.join("local_repo");
        let plugins_dir = base.join("plugins");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&plugins_dir).unwrap();

        let mut pkg_bytes_v1 = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        pkg_bytes_v1.extend_from_slice(b"pkg-v1");
        std::fs::write(repo_dir.join("demo_pkg.wasm"), &pkg_bytes_v1).unwrap();
        let sha_v1 = core_pkg::sha256_hex(&pkg_bytes_v1);

        std::fs::write(repo_dir.join("bad_pkg.wasm"), b"\0asm\x01\0\0\0bad").unwrap();

        let repo_json = serde_json::json!({
            "name": "official",
            "description": "Local Xiks Test Repo",
            "packages": [
                {
                    "id": "demo",
                    "name": "Demo Package",
                    "version": "1.0.0",
                    "description": "Signed demo module",
                    "author": "Xiks",
                    "kind": "wasm",
                    "file": "demo_pkg.wasm",
                    "sha256": sha_v1
                },
                {
                    "id": "tampered",
                    "name": "Tampered",
                    "version": "1.0.0",
                    "kind": "wasm",
                    "file": "bad_pkg.wasm",
                    "sha256": "0000000000000000000000000000000000000000000000000000000000000000"
                }
            ]
        });
        std::fs::write(
            repo_dir.join("xiks-repo.json"),
            serde_json::to_vec_pretty(&repo_json).unwrap(),
        )
        .unwrap();

        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 1,
                inline_bot_username: Some("xiks_bot".into()),
                plugins_dir: plugins_dir.to_string_lossy().to_string(),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();
        core.registry.register_loader(Arc::new(MockDynamicLoader));
        register_builtin_modules(&core.registry).await.unwrap();

        // Register a tiny sink to verify `.pkg list | .sink` pipe support!
        struct PipeSink(ModuleManifest);
        #[async_trait]
        impl ModuleDriver for PipeSink {
            fn manifest(&self) -> &ModuleManifest {
                &self.0
            }
            async fn on_command(
                &self,
                host: &xiks_core::HostBridge,
                inv: &xiks_types::CommandInvocation,
            ) -> Result<()> {
                let text = inv.stdin_text().unwrap_or_default();
                host.telegram_answer(
                    &inv.message,
                    &xiks_types::RichText::plain(format!("PIPED:{text}")),
                    Default::default(),
                )
                .await?;
                Ok(())
            }
        }
        let mut sink_m = ModuleManifest::new("test.sink", "Sink", "0.1.0");
        sink_m.capabilities = xiks_types::CapabilitySet::from_caps([
            xiks_types::Capability::TelegramSend,
            xiks_types::Capability::TelegramMutate,
        ]);
        sink_m.commands = vec![xiks_types::CommandSpec::new("sink", "Sink")];
        core.registry
            .register_module(Arc::new(PipeSink(sink_m)), "builtin".into(), None, true)
            .await
            .unwrap();

        // Connect repo via `.addrepo <dir>`
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 1,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: format!(".addrepo \"{}\"", repo_dir.display()),
                reply_to_msg_id: None,
                timestamp: 1,
            })
            .await
            .unwrap();

        // Pipeline test: `.pkg list | .sink`
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 2,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".pkg list | .sink".into(),
                reply_to_msg_id: None,
                timestamp: 2,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text.starts_with("PIPED:") && text.contains("Demo Package")
        )));

        // SHA-256 verification blocks tampered package cleanly!
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 3,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".pkg install tampered".into(),
                reply_to_msg_id: None,
                timestamp: 3,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text.contains("SHA-256")
        )));
        assert!(!plugins_dir.join("bad_pkg.wasm").exists());

        // Interactive inline UI install via `.pkg info demo` -> click `⬇️ Установить`
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 4,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".pkg info demo".into(),
                reply_to_msg_id: None,
                timestamp: 4,
            })
            .await
            .unwrap();
        let pkg_token = tg
            .calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .unwrap();
        let pkg_card = core.ui.prepare_inline_session_result(&pkg_token).unwrap();
        let install_btn = pkg_card
            .rows
            .iter()
            .flatten()
            .find(|b| b.text.contains("Установить"))
            .and_then(|b| match &b.action {
                CompiledButtonAction::CallbackData(d) => Some(d.clone()),
                _ => None,
            })
            .expect("expected 'Установить' button");
        core.dispatcher
            .dispatch_callback(CallbackEvent {
                session_id: String::new(),
                callback_id: "pkg_cb_1".into(),
                chat_id: Some(1),
                message_id: None,
                is_inline: true,
                inline_message_id: Some("inline_pkg_1".into()),
                user_id: 1,
                payload: install_btn,
            })
            .await
            .unwrap();

        let installed_wasm = plugins_dir.join("demo_pkg.wasm");
        assert!(installed_wasm.is_file());
        assert!(core.registry.module_handle("wasm.demo_pkg").is_some());

        // Bump repo package to v2.0.0 & verify `.pkg update` upgrades cleanly!
        let mut pkg_bytes_v2 = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        pkg_bytes_v2.extend_from_slice(b"pkg-v2");
        std::fs::write(repo_dir.join("demo_pkg.wasm"), &pkg_bytes_v2).unwrap();
        let sha_v2 = core_pkg::sha256_hex(&pkg_bytes_v2);
        let repo_json_v2 = serde_json::json!({
            "name": "official",
            "packages": [{
                "id": "demo",
                "name": "Demo Package",
                "version": "2.0.0",
                "kind": "wasm",
                "file": "demo_pkg.wasm",
                "sha256": sha_v2
            }]
        });
        std::fs::write(
            repo_dir.join("xiks-repo.json"),
            serde_json::to_vec_pretty(&repo_json_v2).unwrap(),
        )
        .unwrap();

        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 5,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".pkg update".into(),
                reply_to_msg_id: None,
                timestamp: 5,
            })
            .await
            .unwrap();

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 6,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".demo_pkg".into(),
                reply_to_msg_id: None,
                timestamp: 6,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text == "pkg-v2"
        )));

        // `.pkg remove demo` unloads module & deletes file.
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 1,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 7,
                sender_id: Some(1),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".pkg remove demo".into(),
                reply_to_msg_id: None,
                timestamp: 7,
            })
            .await
            .unwrap();
        assert!(core.registry.module_handle("wasm.demo_pkg").is_none());
        assert!(!installed_wasm.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn command_access_policy_config_controls_who_can_run_commands() {
        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage.clone(),
            CoreInfo {
                owner_id: 1,
                inline_bot_username: Some("xiks_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();
        register_builtin_modules(&core.registry).await.unwrap();

        core.security
            .set_user_level(20, xiks_types::SecurityLevel::Sudo, "sudo-friend")
            .unwrap();

        let run_as = |uid: i64, cmd: &str, msg_id: i32| IncomingMessage {
            chat_id: 10,
            chat_kind: ChatKind::Group,
            chat_title: None,
            message_id: msg_id,
            sender_id: Some(uid),
            sender_name: None,
            sender_username: None,
            is_outgoing: uid == 1,
            text: cmd.into(),
            reply_to_msg_id: None,
            timestamp: msg_id as i64,
        };

        // 1. Default policy is `sudo`: Sudo (20) can run `.ping` (`Public`), stranger (99) cannot.
        assert_eq!(
            core.config.core_info().command_access,
            xiks_types::CommandAccessPolicy::Sudo
        );
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(run_as(20, ".ping --simple", 1))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Send { text, .. } if text.contains("Pong")
        )));

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(run_as(99, ".ping --simple", 2))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].is_empty());

        // Sudo (20) still cannot invoke Owner-only admin commands like `.cfg`.
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(run_as(20, ".cfg --simple", 4))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].is_empty());

        // 2. Switch to `owner`: now even Sudo (20) and targeted rule stranger are blocked!
        core.security
            .set_targeted_rule("cmd:ping@user:99", xiks_types::SecurityLevel::Public)
            .unwrap();
        core.dispatcher
            .dispatch_message(run_as(1, ".cfg core command_access owner", 5))
            .await
            .unwrap();
        assert_eq!(
            core.config.core_info().command_access,
            xiks_types::CommandAccessPolicy::Owner
        );

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(run_as(20, ".ping --simple", 6))
            .await
            .unwrap();
        core.dispatcher
            .dispatch_message(run_as(99, ".ping --simple", 7))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].is_empty());

        // Owner (1) still works cleanly.
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(run_as(1, ".sec --simple", 8))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. }
                if text.contains("Command Access") && text.contains("owner")
        )));

        // 3. Switch back to `sudo`: stranger (99) has targeted `.ping` grant again, but NOT `.info`.
        core.dispatcher
            .dispatch_message(run_as(1, ".cfg core command_access sudo", 9))
            .await
            .unwrap();
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(run_as(99, ".ping --simple", 10))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Send { text, .. } if text.contains("Pong")
        )));
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(run_as(99, ".info --simple", 11))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].is_empty());
        core.security
            .delete_targeted_rule("cmd:ping@user:99")
            .unwrap();

        // 4. Switch to `public` via inline Choice UI in `.cfg core command_access`!
        core.dispatcher
            .dispatch_message(run_as(1, ".cfg core command_access", 12))
            .await
            .unwrap();
        let cfg_token = tg
            .calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .unwrap();
        let cfg_view = core.ui.prepare_inline_session_result(&cfg_token).unwrap();
        let public_btn = cfg_view
            .rows
            .iter()
            .flatten()
            .find(|b| b.text.trim().ends_with("public"))
            .and_then(|b| match &b.action {
                CompiledButtonAction::CallbackData(d) => Some(d.clone()),
                _ => None,
            })
            .expect("expected 'public' choice button in .cfg core command_access");

        core.dispatcher
            .dispatch_callback(CallbackEvent {
                session_id: String::new(),
                callback_id: "cmd_acl_cb".into(),
                payload: public_btn,
                user_id: 1,
                chat_id: Some(10),
                message_id: None,
                is_inline: true,
                inline_message_id: Some("im_cmd_acl".into()),
            })
            .await
            .unwrap();
        assert_eq!(
            core.config.core_info().command_access,
            xiks_types::CommandAccessPolicy::Public
        );

        // Stranger (99) can now run `.ping`, but STILL cannot run `.cfg` / `.sudo` (Owner-only)!
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(run_as(99, ".ping --simple", 13))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Send { text, .. } if text.contains("Pong")
        )));
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(run_as(99, ".sudo 99 sudo", 14))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].is_empty());

        // 5. Survives SQLite reboot!
        let rebooted = XiksCore::boot(storage, CoreInfo::default(), tg).unwrap();
        assert_eq!(
            rebooted.config.core_info().command_access,
            xiks_types::CommandAccessPolicy::Public
        );
    }

    #[tokio::test]
    async fn sudo_friend_runs_inline_ui_ping_info_help_and_mods_with_valid_entities() {
        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 1,
                prefixes: vec![">".into()],
                inline_bot_username: Some("xiks_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();
        register_builtin_modules(&core.registry).await.unwrap();

        core.security
            .set_user_level(20, xiks_types::SecurityLevel::Sudo, "friend")
            .unwrap();

        let mk_friend_msg = |msg_id: i32, text: &str| IncomingMessage {
            chat_id: 100,
            chat_kind: ChatKind::Group,
            chat_title: Some("Friends".into()),
            message_id: msg_id,
            sender_id: Some(20),
            sender_name: Some("Friend".into()),
            sender_username: Some("friend".into()),
            is_outgoing: false,
            text: text.into(),
            reply_to_msg_id: None,
            timestamp: msg_id as i64,
        };

        let assert_valid_inline = |token: &str| {
            let compiled = core
                .ui
                .prepare_inline_session_result(token)
                .unwrap_or_else(|| panic!("missing inline session {token}"));
            let utf16_len = compiled.content.text.encode_utf16().count() as i32;
            for e in &compiled.content.entities {
                assert!(
                    e.offset >= 0 && e.length > 0 && e.offset + e.length <= utf16_len,
                    "entity {:?} exceeds utf16_len {} for text {:?}",
                    e,
                    utf16_len,
                    compiled.content.text
                );
            }
            compiled
        };

        for (idx, (cmd, expected_substr)) in [
            (">ping", "Pong"),
            (">info", "Xiks"),
            (">help", "Xiks"),
            (">mods", "core."),
        ]
        .into_iter()
        .enumerate()
        {
            let mark = tg.calls.lock().unwrap().len();
            core.dispatcher
                .dispatch_message(mk_friend_msg(10 + idx as i32, cmd))
                .await
                .unwrap();
            let token = tg.calls.lock().unwrap()[mark..]
                .iter()
                .rev()
                .find_map(|c| match c {
                    RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("expected SendInline for Sudo friend running {cmd}"));

            let compiled = assert_valid_inline(&token);
            assert!(
                compiled.content.text.contains(expected_substr),
                "unexpected output for {cmd}: {}",
                compiled.content.text
            );

            // Friend with `ui_access = sudo` can also click the inline button from `>ping`
            // right while `>ping` is the active inline menu in the chat.
            if cmd == ">ping" {
                let help_btn = compiled
                    .rows
                    .iter()
                    .flatten()
                    .find(|b| !b.text.contains("Close") && !b.text.contains("Закрыть"))
                    .and_then(|b| match &b.action {
                        CompiledButtonAction::CallbackData(d) => Some(d.clone()),
                        _ => None,
                    })
                    .expect("expected OpenHelp button on >ping card");
                let cb_mark = tg.calls.lock().unwrap().len();
                core.dispatcher
                    .dispatch_callback(CallbackEvent {
                        session_id: String::new(),
                        callback_id: "sudo_ping_btn".into(),
                        payload: help_btn,
                        user_id: 20,
                        chat_id: Some(100),
                        message_id: None,
                        is_inline: true,
                        inline_message_id: Some("im_ping_btn".into()),
                    })
                    .await
                    .unwrap();
                assert!(tg.calls.lock().unwrap()[cb_mark..].iter().any(|c| matches!(
                    c,
                    RecordedTelegramCall::EditInline { text, .. }
                        if !text.contains("Pong")
                            && (text.contains("Xiks") || text.contains("Help") || text.contains("Помощь") || text.contains("System"))
                )));
            }
        }

        // Owner-only admin commands still stay ignored for Sudo(20).
        for (idx, cmd) in [">cfg", ">sec", ">loadmod", ">pkg"].into_iter().enumerate() {
            let mark = tg.calls.lock().unwrap().len();
            core.dispatcher
                .dispatch_message(mk_friend_msg(30 + idx as i32, cmd))
                .await
                .unwrap();
            assert!(
                tg.calls.lock().unwrap()[mark..].is_empty(),
                "expected {cmd} to remain Owner-only for Sudo(20)"
            );
        }
    }

    #[tokio::test]
    async fn sudoers_subcommands_allow_deny_revoke_rule_and_reply_work() {
        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(false));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 1,
                prefixes: vec![">".into()],
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();
        register_builtin_modules(&core.registry).await.unwrap();

        let owner_msg = |msg_id: i32, text: &str, reply: Option<i32>| IncomingMessage {
            chat_id: 55,
            chat_kind: ChatKind::Group,
            chat_title: None,
            message_id: msg_id,
            sender_id: Some(1),
            sender_name: Some("Owner".into()),
            sender_username: None,
            is_outgoing: true,
            text: text.into(),
            reply_to_msg_id: reply,
            timestamp: msg_id as i64,
        };
        let user_msg = |uid: i64, msg_id: i32, text: &str| IncomingMessage {
            chat_id: 55,
            chat_kind: ChatKind::Group,
            chat_title: None,
            message_id: msg_id,
            sender_id: Some(uid),
            sender_name: Some(format!("U{uid}")),
            sender_username: None,
            is_outgoing: false,
            text: text.into(),
            reply_to_msg_id: None,
            timestamp: msg_id as i64,
        };

        // 1. User 99 has NO full sudo, so `>ping` and `>mods` fail under default `command_access = sudo`.
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(user_msg(99, 1, ">ping"))
            .await
            .unwrap();
        core.dispatcher
            .dispatch_message(user_msg(99, 2, ">mods"))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].is_empty());

        // 2. Grant ONLY `ping` and `mods` to user 99 via sudoers `>sudo allow 99 ping mods`.
        core.dispatcher
            .dispatch_message(owner_msg(3, ">sudo allow 99 ping >mods", None))
            .await
            .unwrap();

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(user_msg(99, 4, ">ping"))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Send { text, .. } if text.contains("Pong")
        )));
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(user_msg(99, 5, ">mods"))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Send { text, .. } if text.contains("core.")
        )));
        // Unrelated `>info` and `>cfg` remain denied!
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(user_msg(99, 6, ">info"))
            .await
            .unwrap();
        core.dispatcher
            .dispatch_message(user_msg(99, 7, ">cfg"))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].is_empty());

        // 3. `>sudo revoke 99 ping` revokes `ping` cleanly while `mods` stays.
        core.dispatcher
            .dispatch_message(owner_msg(8, ">sudo revoke 99 ping", None))
            .await
            .unwrap();
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(user_msg(99, 9, ">ping"))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].is_empty());
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(user_msg(99, 10, ">mods"))
            .await
            .unwrap();
        assert!(!tg.calls.lock().unwrap()[mark..].is_empty());

        // 4. Reply-based `>sudo` adds user 77 (saving sender_name note), then `>sudo deny 77 mods` blocks `mods` only!
        tg.seed_message(IncomingMessage {
            chat_id: 55,
            chat_kind: ChatKind::Group,
            chat_title: None,
            message_id: 500,
            sender_id: Some(77),
            sender_name: Some("Buddy".into()),
            sender_username: None,
            is_outgoing: false,
            text: "hey".into(),
            reply_to_msg_id: None,
            timestamp: 11,
        });
        core.dispatcher
            .dispatch_message(owner_msg(12, ">sudo", Some(500)))
            .await
            .unwrap();
        assert_eq!(
            core.security.user_level(77, false).unwrap(),
            xiks_types::SecurityLevel::Sudo
        );
        core.dispatcher
            .dispatch_message(owner_msg(13, ">sudo deny mods", Some(500)))
            .await
            .unwrap();

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(user_msg(77, 14, ">ping"))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Send { text, .. } if text.contains("Pong")
        )));
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(user_msg(77, 15, ">mods"))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].is_empty());

        // 5. `>sudo rule` (absorbed `.tsec`) allows unlocking a module globally for sudoers and deleting it.
        core.dispatcher
            .dispatch_message(owner_msg(16, ">sudo rule core.sys sudo", None))
            .await
            .unwrap();
        core.dispatcher
            .dispatch_message(owner_msg(17, ">sudo list --simple", None))
            .await
            .unwrap();
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(owner_msg(18, ">sudo del", Some(500)))
            .await
            .unwrap();
        assert_eq!(
            core.security.user_level(77, false).unwrap(),
            xiks_types::SecurityLevel::Public
        );
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text.contains("77")
        )));
    }

    #[tokio::test]
    async fn xiks_repo_validation_and_dual_source_choice_prompt_work() {
        // 1. Manifest missing both `file` and `src` must fail validation cleanly.
        let invalid_json = br#"{
            "name": "broken",
            "packages": [{ "id": "empty_pkg", "name": "Broken" }]
        }"#;
        let err = core_pkg::parse_repo_json_bytes(invalid_json, "broken", "test", None, None)
            .unwrap_err();
        assert!(err.to_string().contains("file") && err.to_string().contains("src"));

        // 2. GitHub relative `src` resolves to `.git` URL + `rev` + `subdir`.
        let gh_src_json = br#"{
            "name": "xiks-mods",
            "packages": [{
                "id": "busybox",
                "name": "BusyBox",
                "src": "plugins/busybox"
            }]
        }"#;
        let parsed_gh = core_pkg::parse_repo_json_bytes(
            gh_src_json,
            "xiks-mods",
            "org/xiks-mods",
            Some("https://raw.githubusercontent.com/org/xiks-mods/main"),
            None,
        )
        .unwrap();
        assert_eq!(
            parsed_gh.packages[0].src.as_deref(),
            Some("https://github.com/org/xiks-mods.git")
        );
        assert_eq!(parsed_gh.packages[0].rev.as_deref(), Some("main"));
        assert_eq!(
            parsed_gh.packages[0].subdir.as_deref(),
            Some("plugins/busybox")
        );

        // 3. Dual-source package (both `file` and `src`) prompts user; supports prebuilt `--bin` and Cargo `--src`!
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("xiks_dual_pkg_{uniq}"));
        let repo_dir = base.join("repo");
        let src_dir = repo_dir.join("mini_mod");
        let plugins_dir = base.join("plugins");
        let data_dir = base.join("data");
        std::fs::create_dir_all(src_dir.join("src")).unwrap();
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        std::fs::write(
            src_dir.join("Cargo.toml"),
            "[package]\nname = \"mini_dual_mod\"\nversion = \"0.3.0\"\nedition = \"2024\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n",
        )
        .unwrap();
        std::fs::write(
            src_dir.join("src/lib.rs"),
            "#[unsafe(no_mangle)]\npub extern \"C\" fn xiks_smoke() -> i32 { 42 }\n",
        )
        .unwrap();

        let mut prebuilt = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        prebuilt.extend_from_slice(b"prebuilt-bin");
        std::fs::write(repo_dir.join("mini_dual.wasm"), &prebuilt).unwrap();

        let repo_manifest = serde_json::json!({
            "name": "dualrepo",
            "packages": [{
                "id": "dualmod",
                "name": "Dual Module",
                "version": "0.3.0",
                "file": "mini_dual.wasm",
                "src": "mini_mod",
                "file_name": "mini_dual.wasm"
            }]
        });
        std::fs::write(
            repo_dir.join("xiks-repo.json"),
            serde_json::to_vec_pretty(&repo_manifest).unwrap(),
        )
        .unwrap();

        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 1,
                inline_bot_username: Some("xiks_bot".into()),
                plugins_dir: plugins_dir.to_string_lossy().to_string(),
                data_dir: data_dir.to_string_lossy().to_string(),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();
        core.registry.register_loader(Arc::new(MockDynamicLoader));
        register_builtin_modules(&core.registry).await.unwrap();

        let run_owner = |msg_id: i32, text: &str| IncomingMessage {
            chat_id: 1,
            chat_kind: ChatKind::Private,
            chat_title: None,
            message_id: msg_id,
            sender_id: Some(1),
            sender_name: None,
            sender_username: None,
            is_outgoing: true,
            text: text.into(),
            reply_to_msg_id: None,
            timestamp: msg_id as i64,
        };

        core.dispatcher
            .dispatch_message(run_owner(
                1,
                &format!(".repo add \"{}\"", repo_dir.display()),
            ))
            .await
            .unwrap();

        // Running `.pkg install dualmod` WITHOUT `--bin` / `--src` must ask the user instead of installing!
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(run_owner(2, ".pkg install dualmod"))
            .await
            .unwrap();
        assert!(core.registry.module_handle("wasm.mini_dual").is_none());

        let choice_token = tg.calls.lock().unwrap()[mark..]
            .iter()
            .rev()
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .expect("expected interactive choice prompt when both file and src exist");
        let choice_view = core
            .ui
            .prepare_inline_session_result(&choice_token)
            .unwrap();
        assert!(
            choice_view.content.text.contains("dualmod")
                && choice_view.content.text.contains(".wasm")
        );
        let bin_btn = choice_view
            .rows
            .iter()
            .flatten()
            .find(|b| b.text.contains("Скачать .wasm"))
            .and_then(|b| match &b.action {
                CompiledButtonAction::CallbackData(d) => Some(d.clone()),
                _ => None,
            })
            .expect("expected 'Скачать .wasm' button");
        let has_src_btn = choice_view
            .rows
            .iter()
            .flatten()
            .any(|b| b.text.contains("Собрать из исходников"));
        assert!(has_src_btn);

        // Choosing prebuilt downloads `file` cleanly.
        core.dispatcher
            .dispatch_callback(CallbackEvent {
                session_id: String::new(),
                callback_id: "choose_bin_cb".into(),
                chat_id: Some(1),
                message_id: None,
                is_inline: true,
                inline_message_id: Some("im_choose_bin".into()),
                user_id: 1,
                payload: bin_btn,
            })
            .await
            .unwrap();
        assert!(core.registry.module_handle("wasm.mini_dual").is_some());

        // Reinstalling with `--src` invokes Cargo + cargo_metadata and logs live stages before completing!
        let mark_src = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(run_owner(3, ".pkg install -f --src dualmod"))
            .await
            .unwrap();
        let src_edits: Vec<String> = tg.calls.lock().unwrap()[mark_src..]
            .iter()
            .filter_map(|c| match c {
                RecordedTelegramCall::Edit { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            src_edits.len() >= 4,
            "expected live progress edits, got: {src_edits:?}"
        );
        assert!(src_edits.iter().any(|t| t.contains("Cargo.toml")));
        assert!(src_edits.iter().any(|t| t.contains("Загружаю модуль")));
        assert!(
            src_edits
                .last()
                .is_some_and(|t| t.contains("Пакет установлен"))
        );
        let rebuilt_bytes = std::fs::read(plugins_dir.join("mini_dual.wasm")).unwrap();
        assert_ne!(rebuilt_bytes, prebuilt);
        assert!(xiks_core::module_source::is_wasm_magic(&rebuilt_bytes));

        // `.loadmod <local_cargo_dir>` builds and loads directly too, logging live steps!
        let mark_load = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(run_owner(
                4,
                &format!(".loadmod -f \"{}\"", src_dir.display()),
            ))
            .await
            .unwrap();
        let load_edits: Vec<String> = tg.calls.lock().unwrap()[mark_load..]
            .iter()
            .filter_map(|c| match c {
                RecordedTelegramCall::Edit { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            load_edits.len() >= 4,
            "expected loadmod progress edits, got: {load_edits:?}"
        );
        assert!(load_edits.iter().any(|t| t.contains("Cargo.toml")));
        assert!(
            load_edits
                .last()
                .is_some_and(|t| t.contains("Модуль загружен"))
        );
        assert!(core.registry.module_handle("wasm.mini_dual_mod").is_some());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn help_and_config_studio_navigation_separates_studio_root_and_module_list() {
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
        register_builtin_modules(&core.registry).await.unwrap();

        let button_payload = |token: &str, needle: &str| -> String {
            let compiled = core.ui.prepare_inline_session_result(token).unwrap();
            compiled
                .rows
                .iter()
                .flatten()
                .find(|b| b.text.contains(needle))
                .and_then(|b| match &b.action {
                    CompiledButtonAction::CallbackData(d) => Some(d.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    let labels: Vec<&str> = compiled
                        .rows
                        .iter()
                        .flatten()
                        .map(|b| b.text.as_str())
                        .collect();
                    panic!("missing button containing '{needle}' in {:?}", labels);
                })
        };
        let click = |cb_id: &str, payload: String| {
            let dispatcher = core.dispatcher.clone();
            let cb_id = cb_id.to_string();
            async move {
                dispatcher
                    .dispatch_callback(CallbackEvent {
                        session_id: String::new(),
                        callback_id: cb_id,
                        payload,
                        user_id: 1,
                        chat_id: None,
                        message_id: None,
                        is_inline: true,
                        inline_message_id: Some("im_nav".into()),
                    })
                    .await
                    .unwrap();
            }
        };

        // 1. Open `.help core.config` -> module detail shows "Список модулей" & "Настроить".
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 1,
                sender_id: Some(1),
                sender_name: Some("Owner".into()),
                sender_username: None,
                is_outgoing: true,
                text: ".help core.config".into(),
                reply_to_msg_id: None,
                timestamp: 10,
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
            .expect("expected inline help view");

        let _ = button_payload(&token, "Список модулей");
        let configure_btn = button_payload(&token, "Настроить");

        // 2. Click "Настроить" -> enters `Настройки • core.config` with separated nav buttons:
        //    - Главное меню Config Studio (`OpenConfig { module_id: None }`)
        //    - К модулю (`OpenHelp { module_id: Some("core.config") }`)
        //    - Список модулей (`OpenHelp { module_id: None }`)
        click("cb_cfg", configure_btn).await;
        let fields_view = core.ui.prepare_inline_session_result(&token).unwrap();
        assert!(fields_view.content.text.contains("Настройки • core.config"));
        assert!(
            !fields_view
                .rows
                .iter()
                .flatten()
                .any(|b| b.text.contains("Все модули"))
        );
        let studio_root_btn = button_payload(&token, "Главное меню Config Studio");
        let _ = button_payload(&token, "К модулю");
        let _ = button_payload(&token, "Список модулей");

        // 3. Click "Главное меню Config Studio" -> opens Config Studio root with "Список модулей".
        click("cb_studio", studio_root_btn).await;
        let studio_view = core.ui.prepare_inline_session_result(&token).unwrap();
        assert!(studio_view.content.text.contains("Config Studio"));
        let to_modules_btn = button_payload(&token, "Список модулей");

        // 4. Click "Список модулей" -> returns to Help catalog ("Каталог модулей").
        click("cb_mods", to_modules_btn).await;
        let help_list_view = core.ui.prepare_inline_session_result(&token).unwrap();
        assert!(help_list_view.content.text.contains("Каталог модулей"));

        // 5. Click "Закрыть" -> deletes the UI message instead of leaving "Меню закрыто".
        let close_btn = button_payload(&token, "✖");
        let mark = tg.calls.lock().unwrap().len();
        click("cb_close", close_btn).await;
        let calls = tg.calls.lock().unwrap();
        let after_close = &calls[mark..];
        assert!(after_close.iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Delete { chat_id: 77, message_ids } if !message_ids.is_empty()
        )));
        assert!(
            !after_close
                .iter()
                .any(|c| matches!(c, RecordedTelegramCall::EditInline { .. }))
        );
    }

    #[tokio::test]
    async fn auto_clean_ui_deletes_prev_inline_menu_and_toggles_via_cfg() {
        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage.clone(),
            CoreInfo {
                owner_id: 1,
                inline_bot_username: Some("xiks_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();
        register_builtin_modules(&core.registry).await.unwrap();
        assert!(core.config.core_info().auto_clean_ui);

        let send_cmd = |msg_id: i32, text: &str| {
            let disp = core.dispatcher.clone();
            let text = text.to_string();
            async move {
                disp.dispatch_message(IncomingMessage {
                    chat_id: 77,
                    chat_kind: ChatKind::Private,
                    chat_title: None,
                    message_id: msg_id,
                    sender_id: Some(1),
                    sender_name: Some("Owner".into()),
                    sender_username: None,
                    is_outgoing: true,
                    text,
                    reply_to_msg_id: None,
                    timestamp: msg_id as i64,
                })
                .await
                .unwrap();
            }
        };

        // 1. `.ping` (msg 1) -> deletes cmd `1`, sends first inline menu.
        send_cmd(1, ".ping").await;
        let ping_token = tg
            .calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .unwrap();
        let ping_sid = ping_token.strip_prefix("xiks_ui:").unwrap().to_string();
        let ping_mid = core
            .ui
            .get_session(&ping_sid)
            .and_then(|s| s.message_id)
            .expect("expected stored inline message_id");
        let ping_btn = match &core
            .ui
            .prepare_inline_session_result(&ping_token)
            .unwrap()
            .rows[0][0]
            .action
        {
            CompiledButtonAction::CallbackData(d) => d.clone(),
            _ => panic!("expected callback"),
        };

        // 2. `.help` (msg 2) in the SAME chat -> deletes BOTH `2` (outgoing cmd) AND `ping_mid` (old inline UI)!
        let mark = tg.calls.lock().unwrap().len();
        send_cmd(2, ".help").await;
        {
            let recent = &tg.calls.lock().unwrap()[mark..];
            assert!(recent.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::Delete { chat_id: 77, message_ids }
                    if message_ids.contains(&2) && message_ids.contains(&ping_mid)
            )));
        }
        assert!(core.ui.get_session(&ping_sid).is_none());
        // Old button reports expired session cleanly.
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_callback(CallbackEvent {
                session_id: String::new(),
                callback_id: "cb_expired".into(),
                payload: ping_btn,
                user_id: 1,
                chat_id: None,
                message_id: None,
                is_inline: true,
                inline_message_id: Some("im_old".into()),
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::AnswerCallback { text: Some(t), alert: true, .. }
                if t.contains("устарела")
        )));

        // 3. Disable `auto_clean_ui` via `.cfg core auto_clean_ui false` & verify SQLite persistence.
        send_cmd(3, ".cfg core auto_clean_ui false").await;
        assert!(!core.config.core_info().auto_clean_ui);
        let rebooted = XiksCore::boot(storage, CoreInfo::default(), tg.clone()).unwrap();
        assert!(!rebooted.config.core_info().auto_clean_ui);

        // 4. With `auto_clean_ui = false`, `.ping` then `.help` keeps previous `.ping` inline menu intact!
        send_cmd(4, ".ping").await;
        let ping2_token = tg
            .calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .unwrap();
        let ping2_sid = ping2_token.strip_prefix("xiks_ui:").unwrap().to_string();
        let ping2_mid = core.ui.get_session(&ping2_sid).unwrap().message_id.unwrap();

        let mark = tg.calls.lock().unwrap().len();
        send_cmd(5, ".help").await;
        {
            let recent = &tg.calls.lock().unwrap()[mark..];
            assert!(recent.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::Delete { chat_id: 77, message_ids }
                    if message_ids == &[5]
            )));
            assert!(!recent.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::Delete { message_ids, .. } if message_ids.contains(&ping2_mid)
            )));
        }
        assert!(core.ui.get_session(&ping2_sid).is_some());
    }

    #[tokio::test]
    async fn owner_commands_with_false_out_flag_still_delete_command_without_reply() {
        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 777,
                inline_bot_username: Some("xiks_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();
        register_builtin_modules(&core.registry).await.unwrap();
        core.security
            .set_user_level(99, xiks_types::SecurityLevel::Sudo, "friend")
            .unwrap();

        // 1. Saved Messages (`chat_id == owner_id`) where MTProto update carried `out = false`.
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 777,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 11,
                sender_id: None,
                sender_name: None,
                sender_username: None,
                is_outgoing: false,
                text: ".ping".into(),
                reply_to_msg_id: None,
                timestamp: 1,
            })
            .await
            .unwrap();
        {
            let calls = tg.calls.lock().unwrap();
            let recent = &calls[mark..];
            assert!(recent.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::SendInline {
                    chat_id: 777,
                    reply_to: None,
                    ..
                }
            )));
            assert!(recent.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::Delete { chat_id: 777, message_ids }
                    if message_ids.contains(&11)
            )));
        }

        // 2. Supergroup where `sender_id == owner_id` even if MTProto update carried `out = false`.
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: -100555,
                chat_kind: ChatKind::Supergroup,
                chat_title: Some("Group".into()),
                message_id: 22,
                sender_id: Some(777),
                sender_name: Some("Owner".into()),
                sender_username: None,
                is_outgoing: false,
                text: ".help".into(),
                reply_to_msg_id: None,
                timestamp: 2,
            })
            .await
            .unwrap();
        {
            let calls = tg.calls.lock().unwrap();
            let recent = &calls[mark..];
            assert!(recent.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::SendInline {
                    chat_id: -100555,
                    reply_to: None,
                    ..
                }
            )));
            assert!(recent.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::Delete { chat_id: -100555, message_ids }
                    if message_ids.contains(&22)
            )));
        }

        // 3. Friend (sudo) running `.ping` still gets a reply and their message is not deleted.
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: -100999,
                chat_kind: ChatKind::Supergroup,
                chat_title: Some("Friend Group".into()),
                message_id: 33,
                sender_id: Some(99),
                sender_name: Some("Friend".into()),
                sender_username: None,
                is_outgoing: false,
                text: ".ping".into(),
                reply_to_msg_id: None,
                timestamp: 3,
            })
            .await
            .unwrap();
        {
            let calls = tg.calls.lock().unwrap();
            let recent = &calls[mark..];
            assert!(recent.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::SendInline {
                    chat_id: -100999,
                    reply_to: Some(33),
                    ..
                }
            )));
            assert!(
                !recent
                    .iter()
                    .any(|c| matches!(c, RecordedTelegramCall::Delete { .. }))
            );
        }
    }

    #[tokio::test]
    async fn backup_and_restore_work_via_config_cli_flags_and_chat_reply() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("xiks_backup_mod_test_{uniq}"));
        let plugins_a = base.join("host_a/plugins");
        let data_a = base.join("host_a/data");
        let plugins_b = base.join("host_b/plugins");
        let data_b = base.join("host_b/data");
        std::fs::create_dir_all(&plugins_a).unwrap();
        std::fs::create_dir_all(&data_a).unwrap();
        let toml_a = base.join("host_a/xiks.toml");
        std::fs::write(&toml_a, "api_id = 1\napi_hash = \"secret\"\n").unwrap();

        let wasm_alpha = plugins_a.join("alpha.wasm");
        let wasm_beta = plugins_a.join("beta.wasm");
        std::fs::write(&wasm_alpha, b"\0asm\x01\0\0\0alpha_mod").unwrap();
        std::fs::write(&wasm_beta, b"\0asm\x01\0\0\0beta_mod").unwrap();

        // Boot Host A with two loaded modules, custom prefixes, sudoer, and KV data.
        let storage_a = Storage::open_in_memory().unwrap();
        let tg_a = Arc::new(MemoryTelegramGateway::new(true));
        let core_a = XiksCore::boot(
            storage_a,
            CoreInfo {
                owner_id: 10,
                inline_bot_username: Some("xiks_bot".into()),
                plugins_dir: plugins_a.to_string_lossy().to_string(),
                data_dir: data_a.to_string_lossy().to_string(),
                config_path: toml_a.to_string_lossy().to_string(),
                ..Default::default()
            },
            tg_a.clone(),
        )
        .unwrap();
        core_a.registry.register_loader(Arc::new(MockDynamicLoader));
        register_builtin_modules(&core_a.registry).await.unwrap();

        let send_a = |msg_id: i32, chat_id: i64, text: &str| {
            let disp = core_a.dispatcher.clone();
            let text = text.to_string();
            async move {
                disp.dispatch_message(IncomingMessage {
                    chat_id,
                    chat_kind: ChatKind::Private,
                    chat_title: None,
                    message_id: msg_id,
                    sender_id: Some(10),
                    sender_name: Some("Owner".into()),
                    sender_username: None,
                    is_outgoing: true,
                    text,
                    reply_to_msg_id: None,
                    timestamp: msg_id as i64,
                })
                .await
                .unwrap();
            }
        };

        send_a(1, 10, &format!(".loadmod \"{}\"", wasm_alpha.display())).await;
        send_a(2, 10, &format!(".loadmod \"{}\"", wasm_beta.display())).await;
        send_a(3, 10, ".prefix >").await;
        send_a(4, 10, ">sudo add 55").await;
        core_a
            .storage
            .kv_set_raw("wasm.alpha", "note", r#""hello""#)
            .unwrap();
        core_a
            .storage
            .kv_set_raw("wasm.beta", "note", r#""ignored""#)
            .unwrap();

        // 1. Default `.backup` configured via `.cfg backup`: filter to `alpha` and save to disk (`output_mode = file`).
        send_a(5, 10, ">cfg backup modules_filter wasm.alpha").await;
        let mark = tg_a.calls.lock().unwrap().len();
        send_a(6, 10, ">backup").await;
        let backup_dir = data_a.join("backups");
        let saved_files: Vec<_> = std::fs::read_dir(&backup_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "gz"))
            .collect();
        assert_eq!(saved_files.len(), 1);
        assert!(
            !tg_a.calls.lock().unwrap()[mark..]
                .iter()
                .any(|c| matches!(c, RecordedTelegramCall::SendDocument { .. }))
        );

        // 2. `.backup list --simple` displays local archives.
        let mark = tg_a.calls.lock().unwrap().len();
        send_a(7, 10, ">backup list --simple").await;
        assert!(tg_a.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text.contains(".tar.gz")
        )));

        // 3. CLI overrides: `--to chat --chat here --only modules,configs,kv,core,security -m wasm.alpha`
        //    AND test `--with-toml -p <custom> --to both`:
        let mark = tg_a.calls.lock().unwrap().len();
        send_a(
            8,
            -10077,
            ">backup --to chat --chat here -m wasm.alpha --with-toml",
        )
        .await;
        let sent_doc_bytes = tg_a.calls.lock().unwrap()[mark..]
            .iter()
            .find_map(|c| match c {
                RecordedTelegramCall::SendDocument {
                    chat_id: -10077,
                    file_name,
                    bytes,
                    ..
                } if file_name.ends_with(".tar.gz") => Some(bytes.clone()),
                _ => None,
            })
            .expect("expected SendDocument to target chat -10077");

        let custom_out = base.join("custom_export/snap.tar.gz");
        let mark = tg_a.calls.lock().unwrap().len();
        send_a(
            9,
            10,
            &format!(
                ">backup --to both -p \"{}\" --no-modules -n",
                custom_out.display()
            ),
        )
        .await;
        assert!(!custom_out.exists(), "--dry-run must not write disk file");
        assert!(
            !tg_a.calls.lock().unwrap()[mark..]
                .iter()
                .any(|c| matches!(c, RecordedTelegramCall::SendDocument { .. })),
            "--dry-run must not upload file to Telegram"
        );

        send_a(
            10,
            10,
            &format!(
                ">backup --to file -p \"{}\" --only modules -m wasm.beta",
                custom_out.display()
            ),
        )
        .await;
        assert!(custom_out.is_file());
        let beta_inspect =
            xiks_core::backup::inspect_backup(&std::fs::read(&custom_out).unwrap()).unwrap();
        assert_eq!(
            beta_inspect.manifest.module_ids,
            vec!["wasm.beta".to_string()]
        );
        assert_eq!(beta_inspect.manifest.counts.kv_entries, 0);

        // 4. Restore onto clean Host B by replying to the uploaded `.tar.gz` message in chat!
        let storage_b = Storage::open_in_memory().unwrap();
        let tg_b = Arc::new(MemoryTelegramGateway::new(true));
        let toml_b = base.join("host_b/xiks.toml");
        let core_b = XiksCore::boot(
            storage_b,
            CoreInfo {
                owner_id: 20,
                inline_bot_username: Some("xiks_bot".into()),
                plugins_dir: plugins_b.to_string_lossy().to_string(),
                data_dir: data_b.to_string_lossy().to_string(),
                config_path: toml_b.to_string_lossy().to_string(),
                ..Default::default()
            },
            tg_b.clone(),
        )
        .unwrap();
        core_b.registry.register_loader(Arc::new(MockDynamicLoader));
        register_builtin_modules(&core_b.registry).await.unwrap();

        tg_b.seed_media(
            20,
            500,
            xiks_types::DownloadedMedia {
                file_name: Some("chat_bak.tar.gz".into()),
                mime_type: Some("application/gzip".into()),
                bytes: sent_doc_bytes,
            },
        );

        core_b
            .dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 20,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 1,
                sender_id: Some(20),
                sender_name: Some("OwnerB".into()),
                sender_username: None,
                is_outgoing: true,
                text: ".restore -f --with-toml --simple".into(),
                reply_to_msg_id: Some(500),
                timestamp: 1,
            })
            .await
            .unwrap();

        // Restored prefixes, sudoers, KV, xiks.toml, AND hot-loaded `wasm.alpha` (excluding `wasm.beta`)!
        assert_eq!(core_b.config.core_info().prefixes, vec![">".to_string()]);
        assert_eq!(
            core_b.security.user_level(55, false).unwrap(),
            xiks_types::SecurityLevel::Sudo
        );
        assert_eq!(
            core_b
                .storage
                .kv_get_raw("wasm.alpha", "note")
                .unwrap()
                .as_deref(),
            Some(r#""hello""#)
        );
        assert!(
            core_b
                .storage
                .kv_get_raw("wasm.beta", "note")
                .unwrap()
                .is_none()
        );
        assert!(core_b.registry.module_handle("wasm.alpha").is_some());
        assert!(core_b.registry.module_handle("wasm.beta").is_none());
        assert!(plugins_b.join("alpha.wasm").is_file());
        assert!(toml_b.is_file());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn live_install_progress_streams_for_git_loadmod_and_inline_pkg_src() {
        let has_git = std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_git {
            eprintln!("skipping git progress test: git CLI not found to seed fixture repo");
            return;
        }

        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("xiks_live_git_prog_{uniq}"));
        let git_origin = base.join("origin");
        let repo_dir = base.join("pkg_repo");
        let plugins_dir = base.join("plugins");
        let data_dir = base.join("data");
        std::fs::create_dir_all(git_origin.join("src")).unwrap();
        std::fs::create_dir_all(git_origin.join("plugins/sub/src")).unwrap();
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        std::fs::write(
            git_origin.join("Cargo.toml"),
            "[package]\nname = \"git_live_mod\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n",
        )
        .unwrap();
        std::fs::write(
            git_origin.join("src/lib.rs"),
            "#[unsafe(no_mangle)]\npub extern \"C\" fn ping_live() -> i32 { 1 }\n",
        )
        .unwrap();
        std::fs::write(
            git_origin.join("plugins/sub/Cargo.toml"),
            "[package]\nname = \"pkg_sub_mod\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n",
        )
        .unwrap();
        std::fs::write(
            git_origin.join("plugins/sub/src/lib.rs"),
            "#[unsafe(no_mangle)]\npub extern \"C\" fn ping_sub() -> i32 { 2 }\n",
        )
        .unwrap();

        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&git_origin)
                .args(args)
                .output()
                .expect("git init");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Tester"]);
        run_git(&["config", "commit.gpgsign", "false"]);
        run_git(&["add", "."]);
        run_git(&["commit", "--no-gpg-sign", "-m", "initial"]);

        let canon = std::fs::canonicalize(&git_origin).unwrap_or(git_origin.clone());
        let slash = canon.to_string_lossy().replace('\\', "/");
        let clean = slash.strip_prefix("//?/").unwrap_or(&slash);
        let git_url = if clean.starts_with('/') {
            format!("file://{clean}")
        } else {
            format!("file:///{clean}")
        };

        std::fs::write(
            repo_dir.join("xiks-repo.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "name": "srcgit",
                "packages": [{
                    "id": "gitlive",
                    "name": "Git Live Mod",
                    "version": "0.1.0",
                    "src": git_url,
                    "rev": "main",
                    "subdir": "plugins/sub"
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 1,
                inline_bot_username: Some("xiks_bot".into()),
                plugins_dir: plugins_dir.to_string_lossy().to_string(),
                data_dir: data_dir.to_string_lossy().to_string(),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();
        core.registry.register_loader(Arc::new(MockDynamicLoader));
        register_builtin_modules(&core.registry).await.unwrap();

        let msg = |id: i32, text: &str| IncomingMessage {
            chat_id: 9,
            chat_kind: ChatKind::Private,
            chat_title: None,
            message_id: id,
            sender_id: Some(1),
            sender_name: None,
            sender_username: None,
            is_outgoing: true,
            text: text.into(),
            reply_to_msg_id: None,
            timestamp: id as i64,
        };

        // 1. `.loadmod <file:///...>` logs Git clone -> Cargo build -> save -> load live!
        let mark_git = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(msg(1, &format!(".loadmod {git_url}")))
            .await
            .unwrap();
        let git_edits: Vec<String> = tg.calls.lock().unwrap()[mark_git..]
            .iter()
            .filter_map(|c| match c {
                RecordedTelegramCall::Edit { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            git_edits
                .iter()
                .any(|t| t.contains("Клонирую Git-репозиторий"))
        );
        assert!(git_edits.iter().any(|t| t.contains("Cargo.toml")));
        assert!(
            git_edits
                .iter()
                .any(|t| t.contains("Загружаю модуль в runtime"))
        );
        assert!(
            git_edits
                .last()
                .is_some_and(|t| t.contains("Модуль загружен"))
        );
        assert!(core.registry.module_handle("wasm.git_live_mod").is_some());

        // 2. Inline UI callback installation updates the inline card live through build stages!
        core.dispatcher
            .dispatch_message(msg(2, &format!(".repo add \"{}\"", repo_dir.display())))
            .await
            .unwrap();
        core.dispatcher
            .dispatch_message(msg(3, ".pkg info gitlive"))
            .await
            .unwrap();
        let pkg_token = tg
            .calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .unwrap();
        let pkg_card = core.ui.prepare_inline_session_result(&pkg_token).unwrap();
        let build_btn = pkg_card
            .rows
            .iter()
            .flatten()
            .find(|b| b.text.contains("Собрать"))
            .and_then(|b| match &b.action {
                CompiledButtonAction::CallbackData(d) => Some(d.clone()),
                _ => None,
            })
            .expect("expected 'Собрать' button");

        let mark_cb = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_callback(CallbackEvent {
                session_id: String::new(),
                callback_id: "cb_git_src".into(),
                chat_id: Some(9),
                message_id: None,
                is_inline: true,
                inline_message_id: Some("im_git_src".into()),
                user_id: 1,
                payload: build_btn,
            })
            .await
            .unwrap();
        let inline_edits: Vec<String> = tg.calls.lock().unwrap()[mark_cb..]
            .iter()
            .filter_map(|c| match c {
                RecordedTelegramCall::EditInline { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            inline_edits.len() >= 4,
            "expected inline progress edits, got: {inline_edits:?}"
        );
        assert!(
            inline_edits
                .iter()
                .any(|t| t.contains("Клонирую Git-репозиторий"))
        );
        assert!(inline_edits.iter().any(|t| t.contains("Cargo.toml")));
        assert!(
            inline_edits
                .iter()
                .any(|t| t.contains("Загружаю модуль в runtime"))
        );
        assert!(
            inline_edits
                .last()
                .is_some_and(|t| t.contains("Установлен") && t.contains("wasm.pkg_sub_mod"))
        );
        assert!(core.registry.module_handle("wasm.pkg_sub_mod").is_some());

        // 3. Failed `.loadmod` reports completed steps before the failing ❌ step + Причина!
        let mark_err = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(msg(4, ".loadmod file:///nonexistent_xiks_git_repo"))
            .await
            .unwrap();
        let err_edits: Vec<String> = tg.calls.lock().unwrap()[mark_err..]
            .iter()
            .filter_map(|c| match c {
                RecordedTelegramCall::Edit { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            err_edits
                .iter()
                .any(|t| t.contains("Клонирую Git-репозиторий"))
        );
        assert!(
            err_edits
                .last()
                .is_some_and(|t| t.contains("❌") && t.contains("Причина:"))
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
