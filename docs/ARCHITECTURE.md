# Xiks Architecture

**Xiks** is a modular, customizable Telegram userbot built in Rust around [`grammers-*`](https://github.com/Lonami/grammers) with a dual-session runtime (User MTProto + Companion Inline Bot), a declarative rich UI & theming engine, and a hybrid plugin system combining **WASM Component Model** (`wasmtime` + WIT) plugins, native Rust drivers, and out-of-process runtime bridges (e.g. for Hikka / FTG / Pyrogram compatibility).

---

## 1. Crate Topology

```text
xiks-cli            Binary entry point, onboarding wizard, daemon lifecycle, plugin watcher
 ├── xiks-tg        grammers-client / mtsender / session dual-client runtime (User + Inline Bot)
 ├── xiks-modules   Built-in core modules (.help, .cfg, .mods, .sec, .info, .theme)
 ├── xiks-wasm      WASM Component Model runtime (wasmtime + wasmtime-wasi + WIT host linker)
 ├── xiks-compat    Compatibility protocol, translators & BridgeDriver for Hikka/FTG/Pyrogram
 ├── xiks-core      Dispatcher, ConfigRegistry, SecurityManager, SQLite store, Theme & UI engine
 └── xiks-types     External crate (github.com/xiks-userbot/xiks-types): DTOs, RichText AST, UI schemas

xiks-sdk            External crate (github.com/xiks-userbot/xiks-sdk): guest SDK for wasm32-wasip2
plugins/*           Standalone WASM plugin components compiled against xiks-sdk
```

### Dependency Flow (Strict Acyclic Layering)

- `xiks-types` has zero OS/network/database dependencies and compiles cleanly on both native hosts and `wasm32-wasip2`.
- `xiks-core` depends **only** on `xiks-types` and traits (`TelegramGateway`, `ModuleDriver`), never directly on `grammers` or `wasmtime`. This makes every core subsystem (command parsing, config validation, security rules, UI rendering, inline session state, plugin lifecycle) 100% unit- and integration-testable offline.
- `xiks-tg` implements `TelegramGateway` using `grammers-client`, `grammers-mtsender`, `grammers-session`, and `grammers-tl-types`.
- `xiks-wasm` implements `ModuleDriver` using `wasmtime` + `wit/xiks.wit` Component Model bindings, with fuel/epoch metering and capability enforcement.
- `xiks-compat` implements `ModuleDriver` for external language runtimes (Python worker process speaking NDJSON-RPC over stdin/stdout or UDS).

---

## 2. Dual-Session Telegram Runtime (`xiks-tg`)

Just like Hikka, Xiks pairs two Telegram sessions inside a single async runtime:

1. **User Session (`UserClient`)**
   - Authenticates with phone + login code + optional 2FA password via `grammers-client`, persisted in `SqliteSession`.
   - Receives `Update::NewMessage` and `Update::MessageEdited` for commands (`.help`, `.cfg`, ...) and watchers.
   - Executes user-scoped actions (edit outgoing commands, reply in chats, delete messages, read peer info).
   - Opens interactive inline forms by invoking `messages.getInlineBotResults` + `messages.sendInlineBotResult` targeting the companion bot username.

2. **Companion Inline Bot Session (`BotClient`, optional)**
   - Authenticates with a `@BotFather` token (`bot_sign_in`), persisted in a separate `SqliteSession`.
   - Handles `Update::InlineQuery` -> `messages.setInlineBotResults` to deliver rich inline cards, menus, and forms with `ReplyInlineMarkup`.
   - Handles **both** `Update::CallbackQuery` (bot-sent messages) and `Update::InlineCallbackQuery` (`InputBotInlineMessageID` / `InputBotInlineMessageID64` from inline-sent forms) -> `messages.setBotCallbackAnswer` + `messages.editInlineBotMessage`.
   - **Graceful Fallback**: When the bot token is absent, or inline bots are blocked in a chat/group, `UiEngine` automatically renders the same declarative `UiView` as a clean, themed text message using Telegram blockquotes (`<blockquote expandable>`).

---

## 3. Declarative Beauty, Themes & UTF-16 Entity Compiler

### RichText AST & UTF-16 Compiler (`xiks-types::ui`)
Telegram MTProto measures entity `offset` and `length` in **UTF-16 code units**, not Rust UTF-8 bytes or Unicode scalar counts. `xiks-types` provides:
- `RichText` builder (`bold`, `italic`, `underline`, `strike`, `spoiler`, `code`, `pre`, `link`, `mention`, `custom_emoji`, `blockquote`, `expandable_blockquote`)
- `parse_telegram_html` (supporting `<b>`, `<i>`, `<u>`, `<s>`, `<code>`, `<pre language="...">`, `<blockquote>`, `<blockquote expandable>`, `<tg-spoiler>`, `<a href="...">`, `<tg-emoji emoji-id="...">`, and HTML entities)
- Output: `(plain_text: String, entities: Vec<TextEntity>)` with exact UTF-16 offsets, verified against multi-byte Cyrillic and surrogate-pair emojis (`🚀`, `✨`, `⚡`).

### Theme Engine (`xiks-core::ui::Theme`)
Built-in presets (`aurora`, `cyberpunk`, `minimal`, `monokai`, `hikka`) plus full customization:
- Frame style (`RoundedBox`, `Blockquote`, `ExpandableCard`, `MinimalBar`, `Clean`)
- Semantic badges (`ok`, `err`, `warn`, `info`, `loading`, `config`, `module`, `command`, `lock`, `star`) with optional Telegram Custom Emoji IDs (`<tg-emoji>`)
- Interactive `.cfg` Studio supporting one-tap boolean toggles, enum pills, numeric steppers, live chat reply capture for strings/lists/secrets, and reset-to-default.
- Short opaque callback tokens stored in `UiSessionManager` (with TTL) so arbitrary payloads never hit Telegram's 64-byte `callback_data` limit.

---

## 4. Hybrid Plugin System & Capability Security

Every module—whether built-in Rust, a sandboxed `.wasm` component, or an external compatibility bridge—presents:
1. `ModuleManifest`: metadata, localized descriptions (`en`, `ru`, ...), declared `Capability` flags, `CommandSpec`s, `WatcherSpec`s, `LoopSpec`s, `ConfigSchema`.
2. `ModuleDriver`: async lifecycle & event hooks (`on_load`, `on_unload`, `on_command`, `on_watcher`, `on_callback`, `on_inline_query`, `on_tick`, `on_config_changed`).
3. `HostBridge`: capability-guarded facade giving the module access to namespaced SQLite storage, typed config, Telegram messaging, declarative UI views, and outbound HTTP.

### Capability Guard (`SecurityManager`)
Plugins cannot silently read chats, make HTTP requests, or call raw TL methods without explicit capabilities:
- `TelegramRead`, `TelegramSend`, `TelegramMutate`, `TelegramRawTl`
- `Storage`, `InlineUi`, `Network`, `Scheduler`, `HostControl`

User access control uses a simplified model: `Owner`, `Sudo`, and `Public`, plus sudoers-style per-user (`>sudo allow|deny|revoke`) and scoped (`>sudo rule`) overrides.
