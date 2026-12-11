pub mod bridge;
pub mod hikka;
pub mod module;
pub mod protocol;
pub mod python;

pub use bridge::{BridgeDriver, BridgeTransport, InMemoryBridgeTransport, WorkerSideHandle};
pub use hikka::{
    HikkaButtonDto, HikkaCommandDto, HikkaConfigDto, HikkaLoopDto, HikkaModuleDto,
    HikkaValidatorDto, HikkaWatcherDto, convert_hikka_validator, hikka_form_to_ui_view,
    hikka_to_manifest,
};
pub use module::{CompatBridgeModule, register_python_compat};
pub use protocol::{CompatDialect, HostCallKind, HostToWorker, WorkerToHost};
pub use python::{
    PythonModuleMeta, PythonPluginLoader, PythonRuntimeConfig, StdioBridgeTransport,
    detect_system_python, detect_uv_binary, parse_python_metadata,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use xiks_core::{MemoryTelegramGateway, RecordedTelegramCall, Storage, XiksCore};
    use xiks_types::{
        ChatKind, CommandInvocation, ConfigValue, CoreInfo, IncomingMessage, ModuleManifest,
        SendOptions, Validator,
    };

    #[test]
    fn converts_hikka_module_and_validators_accurately() {
        let dto = HikkaModuleDto {
            id: "hikka.demo".into(),
            name: "HikkaDemo".into(),
            version: "1.2.0".into(),
            author: "hikariatama".into(),
            description: "Demo".into(),
            strings: Default::default(),
            strings_ru: Default::default(),
            commands: vec![HikkaCommandDto {
                name: "demo".into(),
                doc: "Run demo".into(),
                ru_doc: Some("Запустить демо".into()),
                aliases: vec!["dm".into()],
                owner_only: true,
                sudo: false,
                ..Default::default()
            }],
            config: vec![
                HikkaConfigDto {
                    option: "API_TOKEN".into(),
                    default: ConfigValue::String("secret".into()),
                    doc: "API key".into(),
                    doc_ru: Some("Ключ API".into()),
                    validator: Some(HikkaValidatorDto::Hidden {
                        inner: Some(Box::new(HikkaValidatorDto::String { length: Some(64) })),
                    }),
                },
                HikkaConfigDto {
                    option: "LIMIT".into(),
                    default: ConfigValue::Int(10),
                    doc: "Limit".into(),
                    doc_ru: None,
                    validator: Some(HikkaValidatorDto::Integer {
                        minimum: Some(1),
                        maximum: Some(100),
                    }),
                },
            ],
            ..Default::default()
        };

        let manifest = hikka_to_manifest(&dto, CompatDialect::Hikka);
        assert_eq!(manifest.commands[0].summary.resolve("ru"), "Запустить демо");
        assert!(manifest.config_schema.fields[0].secret);
        assert!(matches!(
            manifest.config_schema.fields[1].validator,
            Validator::Integer {
                min: Some(1),
                max: Some(100)
            }
        ));
    }

    #[tokio::test]
    async fn bridge_driver_executes_hikka_command_and_ui_form() {
        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 77,
                inline_bot_username: Some("xiks_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();

        let dto = HikkaModuleDto {
            id: "hikka.echo".into(),
            name: "HikkaEcho".into(),
            version: "1.0.0".into(),
            author: "community".into(),
            description: "Echo".into(),
            strings: Default::default(),
            strings_ru: Default::default(),
            commands: vec![HikkaCommandDto {
                name: "hecho".into(),
                doc: "Echo via bridge".into(),
                ru_doc: Some("Эхо через мост".into()),
                aliases: vec![],
                owner_only: true,
                sudo: false,
                ..Default::default()
            }],
            config: vec![],
            ..Default::default()
        };
        let manifest = hikka_to_manifest(&dto, CompatDialect::Hikka);
        let (transport, mut worker) = InMemoryBridgeTransport::pair();
        let driver = BridgeDriver::new(manifest, transport);

        // Spawn simulated Python worker handling OnLoad + OnCommand.
        tokio::spawn(async move {
            while let Some(msg) = worker.from_host.recv().await {
                match msg {
                    HostToWorker::OnLoad { module_id } => {
                        let _ = worker.to_host.send(WorkerToHost::EventAck {
                            module_id,
                            ok: true,
                            error: None,
                        });
                    }
                    HostToWorker::OnCommand {
                        module_id,
                        invocation,
                    } => {
                        let form = hikka_form_to_ui_view(
                            "Hikka Inline",
                            &format!("<b>Echo:</b> {}", invocation.raw_args),
                            &[vec![HikkaButtonDto {
                                text: "Close".into(),
                                callback_id: None,
                                payload: None,
                                url: None,
                                action: Some("close".into()),
                            }]],
                        );
                        let _ = worker.to_host.send(WorkerToHost::HostCall {
                            call_id: 1,
                            module_id: module_id.clone(),
                            call: HostCallKind::UiSendView {
                                chat_id: invocation.message.chat_id,
                                reply_to: Some(invocation.message.message_id),
                                edit_outgoing_msg_id: None,
                                view: form,
                            },
                        });
                        // Wait for HostReply then Ack.
                        let _ = worker.from_host.recv().await;
                        let _ = worker.to_host.send(WorkerToHost::EventAck {
                            module_id,
                            ok: true,
                            error: None,
                        });
                    }
                    _ => {}
                }
            }
        });

        core.registry
            .register_module(driver, "hikka:echo.py".into(), None, true)
            .await
            .unwrap();

        eprintln!("[pytest] 8: running >hmenu");
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 5,
                sender_id: Some(77),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".hecho hello from hikka".into(),
                reply_to_msg_id: None,
                timestamp: 1,
            })
            .await
            .unwrap();

        let calls = tg.calls.lock().unwrap();
        assert!(
            calls
                .iter()
                .any(|c| matches!(c, RecordedTelegramCall::SendInline { .. }))
        );
        let _ = SendOptions::default();
    }

    #[test]
    fn parses_hikka_meta_requires_developer_and_scope() {
        let src = r#"
# meta developer: @hikariatama
# requires: pillow httpx>=0.25 --malicious
# scope: hikka_only hikka_min 4.0.0

from .. import loader
"#;
        let meta = parse_python_metadata(src);
        assert_eq!(meta.developer.as_deref(), Some("@hikariatama"));
        assert_eq!(meta.requires, vec!["pillow", "httpx>=0.25"]);
        assert_eq!(meta.scope, vec!["hikka_only", "hikka_min", "4.0.0"]);
    }

    #[tokio::test]
    async fn real_python_worker_executes_hikka_and_pyrogram_modules() {
        let Some(_py) = detect_system_python(None) else {
            eprintln!("skipping python bridge test: no Python 3 interpreter found");
            return;
        };

        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("xiks_py_test_{uniq}"));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let hikka_path = temp_dir.join("real_hikka_demo.py");
        std::fs::write(
            &hikka_path,
            r#"# meta developer: @tester
# scope: hikka_only

from .. import loader, utils, version, security
import telethon
import hikkatl
from hikkatl.types import Message
from hikkatl.tl.functions.messages import GetHistoryRequest
from telethon.errors import FloodWaitError
from telethon.tl.alltlobjects import LAYER

@loader.tds
class RealHikkaDemoMod(loader.Module):
    """Real Hikka demo"""
    strings = {"name": "RealHikkaDemo", "prefix": "Hi", "cfg_prefix": "Greeting word"}
    strings_ru = {"prefix": "Привет"}

    def __init__(self):
        self.config = loader.ModuleConfig(
            loader.ConfigValue(
                "PREFIX",
                "Привет",
                lambda: self.strings("cfg_prefix"),
                validator=loader.validators.String(length=30),
            )
        )

    async def client_ready(self, client, db):
        self._db = db

    @loader.command(ru_doc="Демо-команда с DB и реплаем", aliases=["rhd"])
    async def hdemocmd(self, message: Message):
        cnt = self.get("hits", 0) + 1
        self.set("hits", cnt)
        reply = await message.get_reply_message()
        target = reply.text if reply else (utils.get_args_raw(message) or "world")
        word = self.config["PREFIX"]
        await utils.answer(message, f"{word}, {target}! #{cnt}")

    @loader.command(ru_doc="Интерактивное меню")
    async def hmenucmd(self, message: Message):
        await self.inline.form(
            text="<b>Menu</b>",
            message=message,
            reply_markup=[[{"text": "Bump", "callback": self._on_bump}]],
        )

    async def _on_bump(self, call):
        await call.answer("Bumped!", show_alert=False)
        await call.edit("<b>Bumped UI!</b>", reply_markup=[])

    @loader.command(ru_doc="Системная информация через Telethon/Hikka шимы")
    async def hsysinfocmd(self, message: Message):
        _ = GetHistoryRequest(limit=1)
        try:
            raise FloodWaitError("test", seconds=1)
        except FloodWaitError:
            pass
        name = telethon.utils.get_display_name(message.sender)
        await utils.answer(
            message,
            f"telethon={telethon.__version__}|hikkatl={hikkatl.__version__}|hikka={'.'.join(map(str, version.__version__))}|layer={LAYER}|tg={self._client.tg_id}|bot={self.inline.bot_username}|ram={utils.get_ram_usage()}|cpu={utils.get_cpu_usage()}|plat={utils.get_platform_info()}|sender={name}|sec={security.OWNER}"
        )
"#,
        )
        .unwrap();

        let pyro_path = temp_dir.join("real_dragon_demo.py");
        std::fs::write(
            &pyro_path,
            r#"from pyrogram import Client, filters
from pyrogram.types import Message
from utils.misc import modules_help, prefix

@Client.on_message(filters.command(["dping", "dp"], prefix) & filters.me)
async def dping_cmd(client: Client, message: Message):
    await message.edit(f"<b>Dragon Pong:</b> {' '.join(message.command[1:])}")

modules_help["dragon_demo"] = {
    "dping [text]": "Dragon Pyrogram ping demo",
}
"#,
        )
        .unwrap();

        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(true));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 77,
                prefixes: vec![">".into()],
                inline_bot_username: Some("xiks_bot".into()),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();

        register_python_compat(&core.registry, &temp_dir)
            .await
            .unwrap();

        // Register a tiny sink module for pipeline test (`>hdemo ... | >sink`).
        struct SinkMod(ModuleManifest);
        #[async_trait::async_trait]
        impl xiks_core::ModuleDriver for SinkMod {
            fn manifest(&self) -> &ModuleManifest {
                &self.0
            }
            async fn on_command(
                &self,
                host: &xiks_core::HostBridge,
                inv: &CommandInvocation,
            ) -> xiks_core::Result<()> {
                host.write_stdout_text(format!("PIPE:[{}]", inv.stdin_text().unwrap_or_default()));
                Ok(())
            }
        }
        let mut sink_m = ModuleManifest::new("test.sink", "Sink", "0.1.0");
        sink_m.commands = vec![xiks_types::CommandSpec::new("sink", "Sink")];
        core.registry
            .register_module(Arc::new(SinkMod(sink_m)), "builtin".into(), None, true)
            .await
            .unwrap();

        // Load real Hikka module via `.pycompat load ...`
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 1,
                sender_id: Some(77),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: format!(">pycompat load \"{}\"", hikka_path.display()),
                reply_to_msg_id: None,
                timestamp: 1,
            })
            .await
            .unwrap();

        // Seed replied-to message and run `>rhd` (Hikka alias + get_reply_message + self.get/set + utils.answer).
        tg.seed_message(IncomingMessage {
            chat_id: 77,
            chat_kind: ChatKind::Private,
            chat_title: None,
            message_id: 99,
            sender_id: Some(88),
            sender_name: Some("Alice".into()),
            sender_username: Some("alice".into()),
            is_outgoing: false,
            text: "Telegram".into(),
            reply_to_msg_id: None,
            timestamp: 0,
        });

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 2,
                sender_id: Some(77),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ">rhd".into(),
                reply_to_msg_id: Some(99),
                timestamp: 2,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text == "Привет, Telegram! #1"
        )));

        // Update ModuleConfig live and pipe `>hdemo Rust | >sink` cleanly.
        let new_val = core
            .config
            .set_from_text("hikka.realhikkademo", "PREFIX", "Здорово")
            .unwrap();
        core.registry
            .notify_config_changed("hikka.realhikkademo", "PREFIX", &new_val)
            .await
            .unwrap();

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 3,
                sender_id: Some(77),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ">hdemo Rust | >sink".into(),
                reply_to_msg_id: None,
                timestamp: 3,
            })
            .await
            .unwrap();
        {
            let calls = tg.calls.lock().unwrap();
            let recent = &calls[mark..];
            assert_eq!(recent.len(), 1);
            assert!(matches!(
                &recent[0],
                RecordedTelegramCall::Edit { text, .. } if text == "PIPE:[Здорово, Rust! #2]"
            ));
        }

        // Inline form + callback roundtrip in real Python subprocess.
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 4,
                sender_id: Some(77),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ">hmenu".into(),
                reply_to_msg_id: None,
                timestamp: 4,
            })
            .await
            .unwrap();
        let token = tg.calls.lock().unwrap()[mark..]
            .iter()
            .find_map(|c| match c {
                RecordedTelegramCall::SendInline { token, .. } => Some(token.clone()),
                _ => None,
            })
            .expect("expected inline form from real Hikka module");
        let compiled = core.ui.prepare_inline_session_result(&token).unwrap();
        let cb_data = match &compiled.rows[0][0].action {
            xiks_core::CompiledButtonAction::CallbackData(d) => d.clone(),
            _ => panic!("expected callback data"),
        };
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_callback(xiks_types::CallbackEvent {
                session_id: String::new(),
                callback_id: "cb_py".into(),
                payload: cb_data,
                user_id: 77,
                chat_id: Some(77),
                message_id: None,
                is_inline: true,
                inline_message_id: Some("im_py".into()),
            })
            .await
            .unwrap();
        {
            let calls = tg.calls.lock().unwrap();
            let recent = &calls[mark..];
            assert!(recent.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::AnswerCallback { text: Some(t), .. } if t == "Bumped!"
            )));
            assert!(recent.iter().any(|c| matches!(
                c,
                RecordedTelegramCall::EditInline { text, .. } if text.contains("Bumped UI!")
            )));
        }

        // Universal `--help --simple` on Hikka command.
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 5,
                sender_id: Some(77),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ">hdemo --help --simple".into(),
                reply_to_msg_id: None,
                timestamp: 5,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text.contains(">rhd") && text.contains("--simple")
        )));

        // System-info Telethon/__version__/hikkatl/utils/security/version checks on live Python.
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 50,
                sender_id: Some(77),
                sender_name: Some("Tester".into()),
                sender_username: None,
                is_outgoing: true,
                text: ">hsysinfo".into(),
                reply_to_msg_id: None,
                timestamp: 5,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. }
                if text.contains("telethon=1.36.0")
                    && text.contains("hikkatl=2.0.0")
                    && text.contains("hikka=1.6.3")
                    && text.contains("layer=181")
                    && text.contains("tg=77")
                    && text.contains("bot=xiks_bot")
                    && text.contains("sender=Tester")
        )));

        // Load real Pyrogram / Dragon module via `PythonPluginLoader` and invoke alias `>dp`.
        let pyro_manifest = core
            .registry
            .load_location(pyro_path.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(pyro_manifest.id, "pyro.dragon_demo");

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 6,
                sender_id: Some(77),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ">dp hello world".into(),
                reply_to_msg_id: None,
                timestamp: 6,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text == "Dragon Pong: hello world"
        )));

        core.registry
            .unload_module("hikka.realhikkademo")
            .await
            .unwrap();
        core.registry
            .unload_module("pyro.dragon_demo")
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn pycompat_reply_attachment_and_code_fence_text_work() {
        let Some(_py) = detect_system_python(None) else {
            eprintln!("skipping python reply test: no Python 3 interpreter found");
            return;
        };

        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("xiks_py_reply_{uniq}"));
        let plugins_dir = temp_dir.join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();

        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(false));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 77,
                prefixes: vec![".".into()],
                plugins_dir: plugins_dir.to_string_lossy().to_string(),
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();
        register_python_compat(&core.registry, &temp_dir)
            .await
            .unwrap();

        // 1. Reply `.pycompat` to a `.py` file attachment.
        let py_file_src = br#"# meta developer: @filedev
from .. import loader, utils

@loader.tds
class ChatGreetMod(loader.Module):
    """Reply attachment test"""
    strings = {"name": "ChatGreet"}

    @loader.command()
    async def hgreet(self, message):
        await utils.answer(message, "Hello from attachment!")
"#;
        tg.seed_media(
            77,
            100,
            xiks_types::DownloadedMedia {
                file_name: Some("chat_greet.py".into()),
                mime_type: Some("text/x-python".into()),
                bytes: py_file_src.to_vec(),
            },
        );
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 101,
                sender_id: Some(77),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".pycompat".into(),
                reply_to_msg_id: Some(100),
                timestamp: 1,
            })
            .await
            .unwrap();
        assert!(plugins_dir.join("chat_greet.py").is_file());

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 102,
                sender_id: Some(77),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".hgreet".into(),
                reply_to_msg_id: None,
                timestamp: 2,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text == "Hello from attachment!"
        )));

        // 2. `.pycompat deps` on Markdown code-fenced snippet inspects `# requires` without installing.
        tg.seed_message(IncomingMessage {
            chat_id: 77,
            chat_kind: ChatKind::Private,
            chat_title: None,
            message_id: 200,
            sender_id: Some(88),
            sender_name: Some("Author".into()),
            sender_username: None,
            is_outgoing: false,
            text: "```python\n# meta developer: @snippetdev\n# requires: httpx>=0.25\nfrom .. import loader, utils\n\n@loader.tds\nclass DepsCheckMod(loader.Module):\n    strings = {\"name\": \"DepsCheck\"}\n```"
                .into(),
            reply_to_msg_id: None,
            timestamp: 3,
        });

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 201,
                sender_id: Some(77),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".pycompat deps --simple".into(),
                reply_to_msg_id: Some(200),
                timestamp: 4,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text.contains("httpx>=0.25")
        )));

        // 3. `.pycompat` on reply code-fenced snippet strips fences, saves `code_echo.py`, loads, and runs `.cecho`.
        tg.seed_message(IncomingMessage {
            chat_id: 77,
            chat_kind: ChatKind::Private,
            chat_title: None,
            message_id: 205,
            sender_id: Some(88),
            sender_name: Some("Author".into()),
            sender_username: None,
            is_outgoing: false,
            text: "```python\n# meta developer: @snippetdev\nfrom .. import loader, utils\n\n@loader.tds\nclass CodeEchoMod(loader.Module):\n    \"\"\"Inline code snippet module\"\"\"\n    strings = {\"name\": \"CodeEcho\"}\n\n    @loader.command()\n    async def cecho(self, message):\n        args = utils.get_args_raw(message)\n        await utils.answer(message, f\"ECHO:{args}\")\n```"
                .into(),
            reply_to_msg_id: None,
            timestamp: 4,
        });

        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 202,
                sender_id: Some(77),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".pycompat".into(),
                reply_to_msg_id: Some(205),
                timestamp: 5,
            })
            .await
            .unwrap();
        assert!(plugins_dir.join("code_echo.py").is_file());

        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(IncomingMessage {
                chat_id: 77,
                chat_kind: ChatKind::Private,
                chat_title: None,
                message_id: 203,
                sender_id: Some(77),
                sender_name: None,
                sender_username: None,
                is_outgoing: true,
                text: ".cecho works".into(),
                reply_to_msg_id: None,
                timestamp: 6,
            })
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Edit { text, .. } if text == "ECHO:works"
        )));

        core.registry
            .unload_module("hikka.chatgreet")
            .await
            .unwrap();
        core.registry.unload_module("hikka.codeecho").await.unwrap();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn hikka_security_decorators_and_sudo_friend_access_work() {
        let Some(_py) = detect_system_python(None) else {
            eprintln!("skipping hikka security test: no Python 3 interpreter found");
            return;
        };

        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("xiks_py_sec_{uniq}"));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mod_path = temp_dir.join("sec_demo.py");
        std::fs::write(
            &mod_path,
            r#"from .. import loader, utils, security

@loader.tds
class SecDemoMod(loader.Module):
    """Security matrix demo"""
    strings = {"name": "SecDemo"}

    @loader.unrestricted
    @loader.command()
    async def hunrestcmd(self, message):
        await utils.answer(message, "UNREST")

    @loader.support
    @loader.command()
    async def hsuppcmd(self, message):
        await utils.answer(message, "SUPP")

    @loader.trusted
    @loader.command()
    async def htrustcmd(self, message):
        await utils.answer(message, "TRUST")

    @loader.sudo
    @loader.command()
    async def hsudocmd(self, message):
        await utils.answer(message, "SUDO")

    @loader.command(security=security.ALL)
    async def hallcmd(self, message):
        await utils.answer(message, "SEC_ALL")

    @loader.command(security=security.SUDO | security.OWNER)
    async def hmaskcmd(self, message):
        await utils.answer(message, "SEC_MASK")

    @loader.command()
    async def hdefcmd(self, message):
        await utils.answer(message, "DEFAULT_OWNER")
"#,
        )
        .unwrap();

        let storage = Storage::open_in_memory().unwrap();
        let tg = Arc::new(MemoryTelegramGateway::new(false));
        let core = XiksCore::boot(
            storage,
            CoreInfo {
                owner_id: 77,
                prefixes: vec![">".into()],
                ..Default::default()
            },
            tg.clone(),
        )
        .unwrap();
        register_python_compat(&core.registry, &temp_dir)
            .await
            .unwrap();

        let manifest = core
            .registry
            .load_location(mod_path.to_str().unwrap(), None)
            .await
            .unwrap();

        let level_of = |name: &str| {
            manifest
                .commands
                .iter()
                .find(|c| c.name == name)
                .map(|c| c.security.level)
                .unwrap()
        };
        assert_eq!(level_of("hunrest"), xiks_types::SecurityLevel::Public);
        assert_eq!(level_of("hsupp"), xiks_types::SecurityLevel::Sudo);
        assert_eq!(level_of("htrust"), xiks_types::SecurityLevel::Sudo);
        assert_eq!(level_of("hsudo"), xiks_types::SecurityLevel::Sudo);
        assert_eq!(level_of("hall"), xiks_types::SecurityLevel::Public);
        assert_eq!(level_of("hmask"), xiks_types::SecurityLevel::Sudo);
        assert_eq!(level_of("hdef"), xiks_types::SecurityLevel::Owner);

        core.security
            .set_user_level(88, xiks_types::SecurityLevel::Sudo, "sudo-friend")
            .unwrap();

        let friend_msg = |msg_id: i32, text: &str| IncomingMessage {
            chat_id: 500,
            chat_kind: ChatKind::Group,
            chat_title: None,
            message_id: msg_id,
            sender_id: Some(88),
            sender_name: Some("Friend".into()),
            sender_username: None,
            is_outgoing: false,
            text: text.into(),
            reply_to_msg_id: None,
            timestamp: msg_id as i64,
        };

        for (idx, (cmd, expected)) in [
            (">hunrest", "UNREST"),
            (">hsupp", "SUPP"),
            (">htrust", "TRUST"),
            (">hsudo", "SUDO"),
            (">hall", "SEC_ALL"),
            (">hmask", "SEC_MASK"),
        ]
        .into_iter()
        .enumerate()
        {
            let mark = tg.calls.lock().unwrap().len();
            core.dispatcher
                .dispatch_message(friend_msg(10 + idx as i32, cmd))
                .await
                .unwrap();
            assert!(
                tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
                    c,
                    RecordedTelegramCall::Send { text, .. } if text == expected
                )),
                "expected Sudo friend to run {cmd}"
            );
        }

        // Undecorated command remains Owner-only until explicitly granted via `.tsec`.
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(friend_msg(20, ">hdef"))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].is_empty());

        core.security
            .set_targeted_rule("cmd:hdef", xiks_types::SecurityLevel::Sudo)
            .unwrap();
        let mark = tg.calls.lock().unwrap().len();
        core.dispatcher
            .dispatch_message(friend_msg(21, ">hdef"))
            .await
            .unwrap();
        assert!(tg.calls.lock().unwrap()[mark..].iter().any(|c| matches!(
            c,
            RecordedTelegramCall::Send { text, .. } if text == "DEFAULT_OWNER"
        )));

        core.registry.unload_module("hikka.secdemo").await.unwrap();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
