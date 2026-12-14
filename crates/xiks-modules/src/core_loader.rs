use crate::install_progress::InstallProgressTracker;
use async_trait::async_trait;
use xiks_core::module_source::{
    ResolvedCommandSource, derive_python_stem, extract_force_and_args, fetch_http_bytes,
    has_extension, is_wasm_magic, looks_like_python_module, resolve_command_source,
    sanitize_file_name, save_module_bytes, strip_code_fence,
};
use xiks_core::rust_builder::{
    clone_and_build_wasm_with_progress, looks_like_git_repo_page, looks_like_git_url,
};
use xiks_core::{CoreError, HostBridge, ModuleDriver, Result};
use xiks_types::{
    ArgSpec, BuiltinAction, CallbackEvent, Capability, CapabilitySet, CommandInvocation,
    CommandSpec, FlagSpec, ListEntry, LocalizedText, ModuleManifest, ModuleSourceKind,
    PagedListView, RichBuilder, SecurityLevel, SecurityRule, UiButton, UiView,
};

pub struct CoreLoaderModule {
    manifest: ModuleManifest,
}

impl Default for CoreLoaderModule {
    fn default() -> Self {
        Self::new()
    }
}

impl CoreLoaderModule {
    pub fn new() -> Self {
        let mut m = ModuleManifest::new("core.loader", "Plugin Loader", env!("CARGO_PKG_VERSION"));
        m.author = "Xiks Core".into();
        m.category = "core".into();
        m.icon = Some("🧩".into());
        m.description = LocalizedText::new("Dynamic WASM and compatibility module manager")
            .with("ru", "Управление динамическими WASM и внешними модулями");
        m.capabilities = CapabilitySet::from_caps([
            Capability::InlineUi,
            Capability::TelegramRead,
            Capability::TelegramSend,
            Capability::TelegramMutate,
            Capability::Network,
            Capability::HostControl,
        ]);
        m.commands = vec![
            CommandSpec::new(
                "mods",
                LocalizedText::new("List installed modules and capabilities")
                    .with("ru", "Список загруженных модулей и их прав"),
            )
            .with_security(SecurityRule {
                level: SecurityLevel::Sudo,
                ..Default::default()
            }),
            CommandSpec::new(
                "loadmod",
                LocalizedText::new("Load a WASM/bridge plugin from path, URL, or chat reply").with(
                    "ru",
                    "Загрузить модуль (.wasm / .py) по пути, URL или реплаем на файл/код",
                ),
            )
            .with_aliases(["dlmod"])
            .with_usage("[-f|--force] [path|url] (или реплаем на файл/код)")
            .with_flags([FlagSpec::switch(
                "force",
                Some('f'),
                LocalizedText::new("Overwrite existing plugin file and reload module").with(
                    "ru",
                    "Перезаписать существующий файл и перезагрузить модуль",
                ),
            )])
            .with_args([ArgSpec::optional(
                "source",
                LocalizedText::new("Path or URL to .wasm/.py plugin, or reply to attachment/code")
                    .with("ru", "Путь или URL к модулю, либо реплай на файл/код"),
            )]),
            CommandSpec::new(
                "reloadmod",
                LocalizedText::new("Hot-reload a module").with("ru", "Перезагрузить модуль"),
            )
            .with_usage("<module_id>")
            .with_args([ArgSpec::required(
                "module_id",
                LocalizedText::new("Module ID to reload").with("ru", "ID модуля"),
            )]),
            CommandSpec::new(
                "unloadmod",
                LocalizedText::new("Unload a module").with("ru", "Выгрузить модуль"),
            )
            .with_usage("<module_id>")
            .with_args([ArgSpec::required(
                "module_id",
                LocalizedText::new("Module ID to unload").with("ru", "ID модуля"),
            )]),
        ];
        Self { manifest: m }
    }

    fn build_mods_view(host: &HostBridge, page: u32) -> Result<UiView> {
        let modules = host.registry()?.list_modules();
        let items = modules
            .into_iter()
            .map(|s| {
                let badge = if s.enabled { "🟢" } else { "⏸️" };
                let caps: Vec<&str> = s.granted_caps.0.iter().map(|c| c.as_str()).collect();
                ListEntry {
                    title: format!("{} ({})", s.manifest.name, s.manifest.id),
                    subtitle: Some(format!(
                        "{:?} • прав: {}",
                        s.manifest.source_kind,
                        if caps.is_empty() {
                            "none".into()
                        } else {
                            caps.join(",")
                        }
                    )),
                    badge: Some(badge.into()),
                    button: if s.manifest.source_kind != ModuleSourceKind::Builtin {
                        Some(UiButton::builtin(
                            format!(
                                "{} {}",
                                if s.enabled { "⏸️" } else { "▶️" },
                                s.manifest.name
                            ),
                            BuiltinAction::ToggleModule {
                                module_id: s.manifest.id,
                            },
                        ))
                    } else {
                        Some(UiButton::builtin(
                            format!("📖 {}", s.manifest.name),
                            BuiltinAction::OpenHelp {
                                module_id: Some(s.manifest.id),
                                page: 0,
                            },
                        ))
                    },
                }
            })
            .collect();

        Ok(UiView::PagedList(PagedListView {
            title: "🧩 Менеджер модулей".into(),
            header: None,
            items,
            page,
            per_page: 8,
            extra_rows: Vec::new(),
            columns: 2,
        }))
    }

    fn classify_downloaded_filename(
        suggested_name: Option<&str>,
        mime_type: Option<&str>,
        bytes: &[u8],
    ) -> Result<String> {
        if is_wasm_magic(bytes) {
            return Ok(sanitize_file_name(
                suggested_name.unwrap_or("module.wasm"),
                Some(".wasm"),
                "module",
            ));
        }
        if suggested_name.is_some_and(|n| has_extension(n, ".wasm")) {
            return Err(CoreError::Plugin {
                module_id: "core.loader".into(),
                message: "файл имеет расширение .wasm, но не содержит заголовок WebAssembly".into(),
            });
        }
        let text_opt = std::str::from_utf8(bytes).ok();
        let looks_py = suggested_name.is_some_and(|n| has_extension(n, ".py"))
            || mime_type.is_some_and(|m| m.to_ascii_lowercase().contains("python"))
            || text_opt.is_some_and(looks_like_python_module);

        if looks_py {
            if let Some(name) = suggested_name.filter(|n| has_extension(n, ".py")) {
                return Ok(sanitize_file_name(name, Some(".py"), "module"));
            }
            let stem = text_opt
                .map(|t| derive_python_stem(t, "chat_mod"))
                .unwrap_or_else(|| "chat_mod".into());
            return Ok(sanitize_file_name(
                &format!("{stem}.py"),
                Some(".py"),
                "chat_mod",
            ));
        }

        Err(CoreError::Plugin {
            module_id: "core.loader".into(),
            message: "неизвестный формат вложения (поддерживаются .wasm и .py модули)".into(),
        })
    }

    async fn save_and_load_bytes(
        &self,
        host: &HostBridge,
        file_name: &str,
        bytes: &[u8],
        force: bool,
        tracker: Option<&InstallProgressTracker>,
    ) -> Result<(ModuleManifest, String)> {
        let plugins_dir = host.core_info().plugins_dir;
        let reg = host.registry()?;
        let predicted = std::path::Path::new(if plugins_dir.trim().is_empty() {
            "plugins"
        } else {
            &plugins_dir
        })
        .join(sanitize_file_name(file_name, None, "downloaded_module"));
        let existed_before = predicted.exists();

        if let Some(t) = tracker {
            t.step(format!("Сохраняю модуль {file_name}…")).await;
        }
        let saved_path = save_module_bytes(&plugins_dir, file_name, bytes, force)?;
        let saved_str = saved_path.to_string_lossy().to_string();
        if let Some(t) = tracker {
            t.step("Загружаю модуль в runtime…").await;
        }
        match reg
            .load_location_with_options(&saved_str, None, force)
            .await
        {
            Ok(manifest) => Ok((manifest, saved_str)),
            Err(err) => {
                if !existed_before {
                    let _ = std::fs::remove_file(&saved_path);
                }
                Err(err)
            }
        }
    }

    async fn handle_loadmod_with_progress(
        &self,
        host: &HostBridge,
        inv: &CommandInvocation,
        tracker: &InstallProgressTracker,
    ) -> Result<(ModuleManifest, Option<String>)> {
        let (force, positional) = extract_force_and_args(inv);
        let explicit = positional.first().map(String::as_str);
        let reg = host.registry()?;

        let Some(source) = resolve_command_source(host, &inv.message, explicit).await? else {
            return Err(CoreError::Plugin {
                module_id: self.manifest.id.clone(),
                message: "укажите путь/URL к модулю (.wasm / .py) или отправьте команду реплаем на файл/код".into(),
            });
        };

        match source {
            ResolvedCommandSource::LocalPath(path) => {
                let candidate = std::path::Path::new(&path);
                if candidate.is_dir() && candidate.join("Cargo.toml").is_file() {
                    let data_dir = host.core_info().data_dir;
                    let data_root = if data_dir.trim().is_empty() {
                        "data".to_string()
                    } else {
                        data_dir
                    };
                    tracker
                        .step("Подготовка к локальной сборке Rust-модуля…")
                        .await;
                    let path_owned = path.clone();
                    let built = tracker
                        .track_build(|tx| async move {
                            clone_and_build_wasm_with_progress(
                                std::path::Path::new(&data_root),
                                &path_owned,
                                None,
                                None,
                                None,
                                tx.as_ref(),
                            )
                            .await
                        })
                        .await?;
                    let (manifest, saved) = self
                        .save_and_load_bytes(
                            host,
                            &built.suggested_file_name,
                            &built.bytes,
                            force,
                            Some(tracker),
                        )
                        .await?;
                    return Ok((manifest, Some(saved)));
                }
                tracker
                    .step(format!("Загружаю локальный модуль {path}…"))
                    .await;
                let manifest = reg.load_location_with_options(&path, None, force).await?;
                Ok((manifest, None))
            }
            ResolvedCommandSource::Url(url) => {
                if looks_like_git_url(&url) || looks_like_git_repo_page(&url) {
                    let data_dir = host.core_info().data_dir;
                    let data_root = if data_dir.trim().is_empty() {
                        "data".to_string()
                    } else {
                        data_dir
                    };
                    tracker.step("Готовлю Git + Rust WASM сборку…").await;
                    let url_owned = url.clone();
                    let built = tracker
                        .track_build(|tx| async move {
                            clone_and_build_wasm_with_progress(
                                std::path::Path::new(&data_root),
                                &url_owned,
                                None,
                                None,
                                None,
                                tx.as_ref(),
                            )
                            .await
                        })
                        .await?;
                    let (manifest, saved) = self
                        .save_and_load_bytes(
                            host,
                            &built.suggested_file_name,
                            &built.bytes,
                            force,
                            Some(tracker),
                        )
                        .await?;
                    return Ok((manifest, Some(saved)));
                }
                tracker
                    .step(format!("Скачиваю модуль по HTTP: {url}…"))
                    .await;
                let (bytes, suggested) = fetch_http_bytes(host, &url).await?;
                let file_name =
                    Self::classify_downloaded_filename(suggested.as_deref(), None, &bytes)?;
                let (manifest, saved) = self
                    .save_and_load_bytes(host, &file_name, &bytes, force, Some(tracker))
                    .await?;
                Ok((manifest, Some(saved)))
            }
            ResolvedCommandSource::Media(media) => {
                tracker.step("Обрабатываю файл из вложения…").await;
                let file_name = Self::classify_downloaded_filename(
                    media.file_name.as_deref(),
                    media.mime_type.as_deref(),
                    &media.bytes,
                )?;
                let (manifest, saved) = self
                    .save_and_load_bytes(host, &file_name, &media.bytes, force, Some(tracker))
                    .await?;
                Ok((manifest, Some(saved)))
            }
            ResolvedCommandSource::ReplyText(text) => {
                tracker.step("Проверяю код модуля из сообщения…").await;
                let clean = strip_code_fence(&text);
                if !looks_like_python_module(&clean) {
                    return Err(CoreError::Plugin {
                        module_id: self.manifest.id.clone(),
                        message: "в сообщении-реплае не найден файл модуля (.wasm / .py), URL или Python-код"
                            .into(),
                    });
                }
                let file_name = format!("{}.py", derive_python_stem(&clean, "reply_mod"));
                let (manifest, saved) = self
                    .save_and_load_bytes(host, &file_name, clean.as_bytes(), force, Some(tracker))
                    .await?;
                Ok((manifest, Some(saved)))
            }
        }
    }
}

#[async_trait]
impl ModuleDriver for CoreLoaderModule {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    async fn on_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        let reg = host.registry()?;

        match inv.command.as_str() {
            "mods" => {
                let view = Self::build_mods_view(host, 0)?;
                host.emit_view(inv, view).await?;
            }
            "loadmod" | "dlmod" => {
                let subtitle = inv.args.iter().find(|a| !a.starts_with('-')).cloned();
                let tracker = InstallProgressTracker::start_chat(
                    host,
                    inv,
                    "Установка модуля",
                    subtitle,
                    "Определяю источник модуля…",
                )
                .await?;
                match self.handle_loadmod_with_progress(host, inv, &tracker).await {
                    Ok((manifest, saved_path)) => {
                        if inv.piped {
                            let mut builder = RichBuilder::new();
                            builder
                                .text("✅ Модуль загружен: ")
                                .bold(&manifest.name)
                                .text(" (")
                                .code(&manifest.id)
                                .text(")");
                            if let Some(saved) = saved_path {
                                builder.newline().text("📁 Файл: ").code(&saved);
                            }
                            let rich = builder.build();
                            host.telegram_answer(&inv.message, &rich, Default::default())
                                .await?;
                        } else {
                            let mut details =
                                vec![("🆔 Модуль".to_string(), manifest.id.clone(), true)];
                            if let Some(saved) = saved_path {
                                details.push(("📁 Файл".to_string(), saved, true));
                            }
                            tracker
                                .finish_success(
                                    format!("Модуль загружен: {}", manifest.name),
                                    details,
                                )
                                .await?;
                        }
                    }
                    Err(err) => {
                        if inv.piped {
                            return Err(err);
                        }
                        if tracker.finish_error(&err).await.is_err() {
                            return Err(err);
                        }
                    }
                }
            }
            "reloadmod" => {
                let id = inv.args.first().ok_or_else(|| CoreError::Plugin {
                    module_id: self.manifest.id.clone(),
                    message: "укажите module_id".into(),
                })?;
                let manifest = reg.reload_module(id).await?;
                let rich = RichBuilder::new()
                    .text("♻️ Перезагружен: ")
                    .bold(&manifest.name)
                    .build();
                host.telegram_answer(&inv.message, &rich, Default::default())
                    .await?;
            }
            "unloadmod" => {
                let id = inv.args.first().ok_or_else(|| CoreError::Plugin {
                    module_id: self.manifest.id.clone(),
                    message: "укажите module_id".into(),
                })?;
                reg.unload_module(id).await?;
                let rich = RichBuilder::new().text("🗑️ Выгружен: ").code(id).build();
                host.telegram_answer(&inv.message, &rich, Default::default())
                    .await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn on_callback(&self, host: &HostBridge, cb: &CallbackEvent) -> Result<()> {
        let action: BuiltinAction = serde_json::from_str(&cb.payload)?;
        let reg = host.registry()?;
        match action {
            BuiltinAction::ToggleModule { module_id } => {
                let currently_enabled = reg
                    .list_modules()
                    .into_iter()
                    .find(|m| m.manifest.id == module_id)
                    .map(|m| m.enabled)
                    .unwrap_or(false);
                reg.set_enabled(&module_id, !currently_enabled)?;
                let view = Self::build_mods_view(host, 0)?;
                host.ui_edit_view(&cb.session_id, view).await?;
                host.ui_answer_callback(
                    &cb.callback_id,
                    Some(if !currently_enabled {
                        "Модуль включён"
                    } else {
                        "Модуль отключён"
                    }),
                    false,
                )
                .await?;
            }
            BuiltinAction::UnloadModule { module_id } => {
                reg.unload_module(&module_id).await?;
                let view = Self::build_mods_view(host, 0)?;
                host.ui_edit_view(&cb.session_id, view).await?;
                host.ui_answer_callback(&cb.callback_id, Some("Выгружен"), false)
                    .await?;
            }
            _ => {}
        }
        Ok(())
    }
}
