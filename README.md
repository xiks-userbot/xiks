# Xiks

Модульный, настраиваемый Telegram-юзербот на Rust на базе **`grammers-*`**, с красивым интерактивным UI (inline-бот + стилизованные карточки), системой тем оформления и гибридной архитектурой плагинов (**WASM Component Model** через `wasmtime` + WIT и мост совместимости для модулей **Hikka / FTG / Dragon / Pyrogram**).

## Структура проекта

- [`xiks-types`](https://github.com/xiks-userbot/xiks-types) — отдельный крейт с общими доменными типами, `RichBuilder` и HTML→UTF-16 компилятором `MessageEntity`, схемами настроек и валидаторов, декларативным UI AST (`FormView`, `PagedListView`, `CardView`, `GalleryView`) и темами.
- [`xiks-sdk`](https://github.com/xiks-userbot/xiks-sdk) — отдельный автономный Rust SDK для написания WASM-плагинов под `wasm32-wasip2`.
- [`crates/xiks-core`](crates/xiks-core/src/lib.rs) — ядро: SQLite persistence (`Storage`), `ConfigManager`, `SecurityManager` (роли `Owner`/`Sudo`/`Public` + sudoers-правила + capability guard), `UiEngine` (рендер тем, сессии, <=64-байтные callback-токены, fallback без бота), `ModuleRegistry`, `Dispatcher`, `rust_builder` (клонирование через `gix` + сборка модулей через `cargo_metadata` с авто-бутстрапом изолированного Rust-тулчейна).
- [`crates/xiks-wasm`](crates/xiks-wasm/src/lib.rs) — хост-рантайм WASM Component Model (`wasmtime` + `wasmtime-wasi` + `wit/xiks.wit`) с ограничением памяти и fuel.
- [`crates/xiks-tg`](crates/xiks-tg/src/lib.rs) — двойной Telegram-клиент на `grammers-*` (User MTProto + Companion Inline Bot, кастомные эмодзи и цветные кнопки `KeyboardButtonStyle`).
- [`crates/xiks-modules`](crates/xiks-modules/src/lib.rs) — встроенные модули (`.help`, `.cfg`, `.theme`, `.prefix`, `.lang`, `.mods`, `.loadmod` с поддержкой файлов/URL/реплаев и Git-исходников, `.repo`, `.pkg` с полями `file`/`src` в `xiks-repo.json`, `.sec`, `.sudo`, `.backup`/`.restore`, `.ping`, `.info`).
- [`crates/xiks-compat`](crates/xiks-compat/src/lib.rs) — внешний мост совместимости с Python-модулями **Hikka / FTG / GeekTG / Heroku / Dragon / Pyrogram** (`PythonPluginLoader`, `.pycompat`, управляемый `py_venv` с `# requires:` и [`xiks_worker.py`](crates/xiks-compat/python/xiks_worker.py)).
- [`crates/xiks-cli`](crates/xiks-cli/src/main.rs) — бинарник `xiks` с интерактивной первичной настройкой.
- [`examples/example-notes`](examples/example-notes/src/lib.rs) — пример WASM-плагина заметок на `xiks-sdk`.
- Шаблон конфигурации: [`xiks.example.toml`](xiks.example.toml).

## Документация

- [Архитектура ядра](docs/ARCHITECTURE.md)
- [Спецификация совместимости с Hikka / FTG / Pyrogram](docs/COMPATIBILITY.md)

## Сборка и тесты

```powershell
# Первичная настройка (создаёт xiks.toml и интерактивно авторизует сессию)
cargo run -p xiks-cli -- run

# Сборка примера WASM-плагина (опционально, тесты также умеют собирать его сами)
cargo build --manifest-path examples/example-notes/Cargo.toml --target wasm32-wasip2

# Запуск всех тестов рабочего пространства
cargo test --workspace
```
