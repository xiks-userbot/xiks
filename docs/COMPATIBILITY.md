# Multi-Userbot Compatibility Specification (Hikka / FTG / Heroku / Dragon / Pyrogram)

Xiks separates **Core Host Semantics** (`xiks-core`) from **Runtime Drivers** (`ModuleDriver`). Because Hikka, Friendly-Telegram (FTG), GeekTG, Heroku, and Dragon-Userbot share clear structural primitives—commands, watchers, inline interactive forms, typed module configs, namespaced KV storage, and targeted ACLs—they run as first-class modules via `xiks-compat` without polluting the Rust core.

---

## 1. Framework Comparison & Mapping to Xiks Core

| Concept | Hikka / FTG / GeekTG / Heroku | Dragon-Userbot / Pyrogram | Xiks Core (`xiks-types` / `xiks-core`) |
|---|---|---|---|
| **Module Unit** | `@loader.tds class FooMod(loader.Module)` | Python module + `modules_help` dict | `ModuleDriver` + `ModuleManifest` |
| **Localization** | `strings = {...}`, `strings_ru = {...}`, `@loader.command(ru_doc=...)` | `modules_help` strings | `LocalizedText` (`en`, `ru`, arbitrary locale codes) |
| **Commands** | `async def foocmd(self, message)` / `@loader.command()` | `@Client.on_message(filters.command(...))` | `CommandSpec` + `on_command(CommandInvocation)` |
| **Watchers** | `async def watcher(self, message)` / `@loader.watcher(...)` | `@Client.on_message(filters...)` | `WatcherSpec` + `on_watcher(IncomingMessage)` |
| **Loops** | `@loader.loop(interval=...)` | `asyncio` tasks | `LoopSpec` + `on_tick(loop_name)` |
| **Config & Validators** | `loader.ModuleConfig(loader.ConfigValue(..., validator=...))` | Custom env / dict | `ConfigSchema` + `ConfigField` + `Validator` |
| **Module Storage** | `self.db.get/set/pointer`, `self.get/set` | SQLite / JSON helpers | `HostBridge::storage_get/set/delete/keys` |
| **Interactive UI** | `self.inline.form`, `self.inline.list`, `self.inline.gallery` | Bot API / inline helpers | `UiView::Form`, `UiView::PagedList`, `UiView::Gallery` |
| **Smart Reply** | `utils.answer(message, text)` | `message.edit` / `message.reply` | `UiContext::answer` (edit outgoing, reply incoming) |
| **Security / ACL** | `@loader.owner`, `@loader.sudo`, `@loader.support` → `sudo`, `tsec` rules | `sudo` / owner filter | `SecurityLevel` (`Owner`/`Sudo`/`Public`) + `.sudo allow/deny/rule` |

---

## 2. Config Validator Equivalence

`xiks-types::config::Validator` natively covers Hikka's `loader.validators` suite:

- `validators.String(length=...)` -> `Validator::String { min_len, max_len }`
- `validators.Integer(minimum=..., maximum=...)` -> `Validator::Integer { min, max }`
- `validators.Float(minimum=..., maximum=...)` -> `Validator::Float { min, max }`
- `validators.Boolean()` -> `Validator::Boolean`
- `validators.Choice([...])` -> `Validator::Choice { options }`
- `validators.Series(validator=..., min_len=..., max_len=...)` -> `Validator::Series { min_len, max_len, item }`
- `validators.Hidden(...)` -> `ConfigField.secret = true` (masked as `••••••` in `.cfg` UI)
- `validators.RegExp(regex=...)` -> `Validator::Regex { pattern }`
- `validators.Link()` -> `Validator::Link`
- `validators.TelegramID()` -> `Validator::TelegramId`
- `validators.Union(...)` -> `Validator::AnyOf(Vec<Validator>)`

---

## 3. Out-of-Process Bridge Architecture (`xiks-compat`)

Because real-world Hikka/FTG/Pyrogram modules import CPython ecosystem packages (`aiohttp`, `pillow`, `bs4`, etc.) and declare `# requires:` dependencies, Python modules execute inside a supervised Python worker process ([`xiks_worker.py`](../crates/xiks-compat/python/xiks_worker.py)) managed externally by `xiks-compat` without pulling Python/Hikka logic into `xiks-core`.

```text
  xiks-core (Host)
       │  ModuleDriver / DynamicModuleLoader
       ▼
  xiks-compat (PythonPluginLoader + CompatBridgeModule `.pycompat`)
       │  Line-delimited JSON-RPC (NDJSON) over stdio pipes
       ▼
  xiks_worker.py (Python 3.10+ / managed data/py_venv)
       ├── hikka / loader / utils / hikkatl / telethon shims
       ├── pyrogram / Client / filters / modules_help shims
       └── loaded .py modules (+ # requires auto-install via uv / pip)
```

### Usage in Xiks
- Place `.py` modules in `plugins/` for automatic startup loading, or run `.loadmod path/to/module.py` (or `.pycompat load path/to/module.py`).
- Inspect `# requires:` headers without executing Python via `.pycompat deps path/to/module.py`.
- Note: MVP targets "well-behaved" high-level Hikka/FTG/Pyrogram modules (`loader.Module`, `ModuleConfig`, `self.db`, `utils.answer`, `self.inline.form`, `get_reply_message`, `iter_messages`, `get_entity`, `Client.on_message`, `modules_help`); raw MTProto TL binary pass-through (`TelegramRawTl`) is intentionally deferred.

### Wire Protocol (`CompatEnvelope` in `xiks-compat`)

1. **Handshake & Registration (`Worker -> Host`)**
   - Worker parses Python modules (AST/import inside isolated venv), extracts `ModuleManifest` + `ConfigSchema` + commands/watchers/loops, and emits `RegisterModule`.
2. **Event Dispatch (`Host -> Worker`)**
   - `DispatchCommand`, `DispatchWatcher`, `DispatchCallback`, `DispatchInlineQuery`, `DispatchTick`, `ConfigChanged`, `Unload`.
3. **Host Callbacks (`Worker -> Host`)**
   - `StorageGet` / `StorageSet` / `StorageDelete` / `StorageKeys`
   - `ConfigGet`
   - `TelegramSend` / `TelegramEdit` / `TelegramDelete` / `TelegramAnswer`
   - `UiSendView` / `UiEditView` / `UiAnswerCallback` / `UiAnswerInline`
   - `Log`

### Inline Callback Mapping for Hikka `self.inline.form`

When a Hikka module calls:
```python
await self.inline.form(
    text="...",
    reply_markup=[[{"text": "Click", "callback": self.my_cb, "args": (1,)}]],
    message=message,
)
```
The Python shim registers `self.my_cb` + args under an opaque local handler ID (e.g., `"cb_1"`) and sends `UiView::Form` to `xiks-core` with `UiButtonAction::Callback { id: "cb_1", payload: "..." }`. `UiSessionManager` turns that into a <=64-byte Telegram `callback_data` token. When clicked, `xiks-core` routes `CallbackEvent` back to `BridgeDriver`, which wakes `self.my_cb(InlineCallProxy, *args)` in Python—preserving full Hikka `call.edit(...)` and `call.answer(...)` semantics!
