use crate::python::{
    PythonModuleMeta, PythonPluginLoader, detect_uv_binary, parse_python_metadata,
};
use async_trait::async_trait;
use std::sync::Arc;
use xiks_core::module_source::{
    ResolvedCommandSource, derive_python_stem, extract_force_and_args, fetch_http_bytes,
    has_extension, is_wasm_magic, looks_like_http_url, looks_like_python_module,
    resolve_command_source, sanitize_file_name, save_module_bytes, strip_code_fence,
};
use xiks_core::{CoreError, HostBridge, ModuleDriver, ModuleRegistry, Result};
use xiks_types::{
    ArgSpec, BuiltinAction, ButtonStyle, Capability, CapabilitySet, CardField, CardStatus,
    CardView, CommandInvocation, CommandSpec, FlagSpec, LocalizedText, ModuleManifest,
    ModuleSourceKind, RichBuilder, UiButton, UiView,
};

/// External compatibility manager module (`.pycompat`) owning Hikka / FTG / Pyrogram bridging.
pub struct CompatBridgeModule {
    manifest: ModuleManifest,
    loader: Arc<PythonPluginLoader>,
}

impl CompatBridgeModule {
    pub fn new(loader: Arc<PythonPluginLoader>) -> Self {
        let mut m = ModuleManifest::new(
            "compat.python",
            "Python / Hikka Compat",
            env!("CARGO_PKG_VERSION"),
        );
        m.author = "Xiks Compat".into();
        m.category = "compat".into();
        m.source_kind = ModuleSourceKind::Builtin;
        m.icon = Some("🐍".into());
        m.description = LocalizedText::new(
            "External Python worker bridge for Hikka, FTG, and Dragon/Pyrogram modules",
        )
        .with(
            "ru",
            "Внешний Python-мост совместимости для модулей Hikka, FTG и Dragon/Pyrogram",
        );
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
                "pycompat",
                LocalizedText::new(
                    "Inspect Python compat bridge, check # requires deps, or load a .py module from path/URL/reply",
                )
                .with(
                    "ru",
                    "Статус Python-моста, # requires и загрузка .py по пути, URL или реплаю (файл/текст)",
                ),
            )
            .with_aliases(["pymod", "hikkaload", "pyload"])
            .with_usage("[deps|load] [-f|--force] [path|url] (или реплаем на .py / текст кода)")
            .with_flags([FlagSpec::switch(
                "force",
                Some('f'),
                LocalizedText::new("Overwrite existing .py file and reload module")
                    .with("ru", "Перезаписать существующий .py файл и перезагрузить модуль"),
            )])
            .with_args([
                ArgSpec::optional(
                    "action",
                    LocalizedText::new("Subcommand (deps, load) or path/URL")
                        .with("ru", "Подкоманда (deps, load) или путь/URL"),
                ),
                ArgSpec::optional(
                    "source",
                    LocalizedText::new("Path or URL to .py module")
                        .with("ru", "Путь или URL к .py-файлу модуля"),
                ),
            ]),
        ];
        Self {
            manifest: m,
            loader,
        }
    }

    async fn inspect_resolved_source(
        &self,
        host: &HostBridge,
        inv: &CommandInvocation,
        explicit: Option<&str>,
    ) -> Result<(String, PythonModuleMeta)> {
        let Some(source) = resolve_command_source(host, &inv.message, explicit).await? else {
            return Err(CoreError::Plugin {
                module_id: self.manifest.id.clone(),
                message: "укажите путь/URL к .py-файлу или отправьте команду реплаем на файл/код: pycompat deps"
                    .into(),
            });
        };
        match source {
            ResolvedCommandSource::LocalPath(path) => {
                let meta = self.loader.inspect_file_metadata(&path).await?;
                Ok((path, meta))
            }
            ResolvedCommandSource::Url(url) => {
                let (bytes, _) = fetch_http_bytes(host, &url).await?;
                let code = decode_python_bytes(&bytes, &self.manifest.id)?;
                Ok((url, parse_python_metadata(&code)))
            }
            ResolvedCommandSource::Media(media) => {
                let code = decode_python_bytes(&media.bytes, &self.manifest.id)?;
                let label = media.file_name.unwrap_or_else(|| "attachment.py".into());
                Ok((label, parse_python_metadata(&code)))
            }
            ResolvedCommandSource::ReplyText(text) => {
                let clean = strip_code_fence(&text);
                Ok(("reply-text".into(), parse_python_metadata(&clean)))
            }
        }
    }

    async fn load_resolved_source(
        &self,
        host: &HostBridge,
        source: ResolvedCommandSource,
        force: bool,
    ) -> Result<(ModuleManifest, Option<String>)> {
        let reg = host.registry()?;
        match source {
            ResolvedCommandSource::LocalPath(path) => {
                let manifest = reg.load_location_with_options(&path, None, force).await?;
                Ok((manifest, None))
            }
            ResolvedCommandSource::Url(url) => {
                let (bytes, suggested) = fetch_http_bytes(host, &url).await?;
                let code = decode_python_bytes(&bytes, &self.manifest.id)?;
                let file_name = suggested
                    .filter(|n| has_extension(n, ".py"))
                    .map(|n| sanitize_file_name(&n, Some(".py"), "url_mod"))
                    .unwrap_or_else(|| format!("{}.py", derive_python_stem(&code, "url_mod")));
                self.save_and_load_python(host, &file_name, code.as_bytes(), force)
                    .await
            }
            ResolvedCommandSource::Media(media) => {
                let code = decode_python_bytes(&media.bytes, &self.manifest.id)?;
                let looks_py = media
                    .file_name
                    .as_deref()
                    .is_some_and(|n| has_extension(n, ".py"))
                    || media
                        .mime_type
                        .as_deref()
                        .is_some_and(|m| m.to_ascii_lowercase().contains("python"))
                    || looks_like_python_module(&code);
                if !looks_py {
                    return Err(CoreError::Plugin {
                        module_id: self.manifest.id.clone(),
                        message: "вложение не похоже на Python/Hikka-модуль (.py)".into(),
                    });
                }
                let file_name = media
                    .file_name
                    .filter(|n| has_extension(n, ".py"))
                    .map(|n| sanitize_file_name(&n, Some(".py"), "chat_mod"))
                    .unwrap_or_else(|| format!("{}.py", derive_python_stem(&code, "chat_mod")));
                self.save_and_load_python(host, &file_name, code.as_bytes(), force)
                    .await
            }
            ResolvedCommandSource::ReplyText(text) => {
                let clean = strip_code_fence(&text);
                if !looks_like_python_module(&clean) {
                    return Err(CoreError::Plugin {
                        module_id: self.manifest.id.clone(),
                        message: "текст реплая не похож на Python/Hikka-модуль (ожидается Python-код или URL)".into(),
                    });
                }
                let file_name = format!("{}.py", derive_python_stem(&clean, "hikka_reply"));
                self.save_and_load_python(host, &file_name, clean.as_bytes(), force)
                    .await
            }
        }
    }

    async fn answer_loaded(
        host: &HostBridge,
        inv: &CommandInvocation,
        manifest: &ModuleManifest,
        saved_path: Option<String>,
    ) -> Result<()> {
        let mut builder = RichBuilder::new();
        builder
            .text("🐍 Python-модуль загружен: ")
            .bold(&manifest.name)
            .text(" (")
            .code(&manifest.id)
            .text(")");
        if let Some(saved) = saved_path {
            builder.newline().text("📁 Файл: ").code(&saved);
        }
        host.telegram_answer(&inv.message, &builder.build(), Default::default())
            .await?;
        Ok(())
    }

    async fn save_and_load_python(
        &self,
        host: &HostBridge,
        file_name: &str,
        bytes: &[u8],
        force: bool,
    ) -> Result<(ModuleManifest, Option<String>)> {
        let plugins_dir = host.core_info().plugins_dir;
        let predicted = std::path::Path::new(if plugins_dir.trim().is_empty() {
            "plugins"
        } else {
            &plugins_dir
        })
        .join(sanitize_file_name(file_name, Some(".py"), "hikka_reply"));
        let existed_before = predicted.exists();

        let saved_path = save_module_bytes(&plugins_dir, file_name, bytes, force)?;
        let saved_str = saved_path.to_string_lossy().to_string();
        match host
            .registry()?
            .load_location_with_options(&saved_str, None, force)
            .await
        {
            Ok(manifest) => Ok((manifest, Some(saved_str))),
            Err(err) => {
                if !existed_before {
                    let _ = std::fs::remove_file(&saved_path);
                }
                Err(err)
            }
        }
    }
}

fn decode_python_bytes(bytes: &[u8], module_id: &str) -> Result<String> {
    if is_wasm_magic(bytes) {
        return Err(CoreError::Plugin {
            module_id: module_id.to_string(),
            message: "это бинарь .wasm; для него используйте .loadmod".into(),
        });
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| CoreError::Plugin {
        module_id: module_id.to_string(),
        message: "файл не является UTF-8 текстом Python-модуля".into(),
    })
}

#[async_trait]
impl ModuleDriver for CompatBridgeModule {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    async fn on_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        let reg = host.registry()?;
        let py_modules: Vec<String> = reg
            .list_modules()
            .into_iter()
            .filter(|m| {
                matches!(
                    m.manifest.source_kind,
                    ModuleSourceKind::HikkaBridge
                        | ModuleSourceKind::PyrogramBridge
                        | ModuleSourceKind::ExternalBridge
                )
            })
            .map(|m| format!("{} ({})", m.manifest.name, m.manifest.id))
            .collect();

        let (force, positional) = extract_force_and_args(inv);
        let sub = positional.first().map(|s| s.to_lowercase());

        match sub.as_deref() {
            Some("deps") => {
                let explicit = positional.get(1).map(String::as_str);
                let (source_label, meta) =
                    self.inspect_resolved_source(host, inv, explicit).await?;
                let view = UiView::Card(CardView {
                    title: "📦 Анализ Python-модуля".into(),
                    status: CardStatus::Info,
                    description: None,
                    fields: vec![
                        CardField {
                            label: "Файл".into(),
                            value: source_label,
                            code: true,
                        },
                        CardField {
                            label: "# requires".into(),
                            value: if meta.requires.is_empty() {
                                "нет внешних зависимостей".into()
                            } else {
                                meta.requires.join(", ")
                            },
                            code: true,
                        },
                        CardField {
                            label: "Разработчик".into(),
                            value: meta.developer.unwrap_or_else(|| "—".into()),
                            code: false,
                        },
                        CardField {
                            label: "Scope".into(),
                            value: if meta.scope.is_empty() {
                                "standard".into()
                            } else {
                                meta.scope.join(" ")
                            },
                            code: true,
                        },
                    ],
                    collapsible_details: None,
                    rows: vec![vec![
                        UiButton::builtin("✖️ Закрыть", BuiltinAction::Close)
                            .with_style(ButtonStyle::Danger),
                    ]],
                });
                host.emit_view(inv, view).await?;
            }
            Some("load") => {
                let explicit = positional.get(1).map(String::as_str);
                let Some(source) = resolve_command_source(host, &inv.message, explicit).await?
                else {
                    return Err(CoreError::Plugin {
                        module_id: self.manifest.id.clone(),
                        message: "укажите путь/URL к .py-файлу или отправьте команду реплаем на файл/текст кода".into(),
                    });
                };
                let (manifest, saved_path) = self.load_resolved_source(host, source, force).await?;
                Self::answer_loaded(host, inv, &manifest, saved_path).await?;
            }
            Some(other) => {
                let raw_other = positional.first().map(String::as_str).unwrap_or(other);
                if looks_like_http_url(raw_other)
                    || has_extension(raw_other, ".py")
                    || std::path::Path::new(raw_other).exists()
                {
                    let source = resolve_command_source(host, &inv.message, Some(raw_other))
                        .await?
                        .ok_or_else(|| CoreError::Plugin {
                            module_id: self.manifest.id.clone(),
                            message: format!("источник '{raw_other}' недоступен"),
                        })?;
                    let (manifest, saved_path) =
                        self.load_resolved_source(host, source, force).await?;
                    Self::answer_loaded(host, inv, &manifest, saved_path).await?;
                } else {
                    return Err(CoreError::Ui(format!(
                        "неизвестная подкоманда '{other}'; используйте: pycompat [deps|load] [-f] [path|url] или реплаем на файл/код"
                    )));
                }
            }
            None => {
                if let Some(reply_or_media) =
                    resolve_command_source(host, &inv.message, None).await?
                {
                    let (manifest, saved_path) = self
                        .load_resolved_source(host, reply_or_media, force)
                        .await?;
                    Self::answer_loaded(host, inv, &manifest, saved_path).await?;
                    return Ok(());
                }
                let python_bin = self
                    .loader
                    .detected_python()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "не найден (укажите XIKS_PYTHON)".into());
                let uv_bin = detect_uv_binary()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "pip fallback".into());
                let details = if py_modules.is_empty() {
                    RichBuilder::new()
                        .italic("Пока не загружено ни одного .py-модуля. Отправьте ")
                        .code(&format!("{}pycompat", inv.prefix_used))
                        .italic(" реплаем на .py-файл, URL или текст кода.")
                        .build()
                } else {
                    RichBuilder::new().text(&py_modules.join("\n")).build()
                };
                let card = UiView::Card(CardView {
                    title: "🐍 Xiks Python / Hikka Compat".into(),
                    status: CardStatus::Info,
                    description: None,
                    fields: vec![
                        CardField {
                            label: "Python".into(),
                            value: python_bin,
                            code: true,
                        },
                        CardField {
                            label: "Пакетный менеджер".into(),
                            value: uv_bin,
                            code: true,
                        },
                        CardField {
                            label: "Venv".into(),
                            value: self.loader.config().venv_dir().display().to_string(),
                            code: true,
                        },
                        CardField {
                            label: "Активных модулей".into(),
                            value: py_modules.len().to_string(),
                            code: true,
                        },
                    ],
                    collapsible_details: Some(details),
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
            }
        }
        Ok(())
    }
}

/// Install external Python compatibility loader & bridge manager into `registry`
/// without adding Python runtime coupling into `xiks-core`.
pub async fn register_python_compat(
    registry: &ModuleRegistry,
    data_dir: impl Into<std::path::PathBuf>,
) -> Result<Arc<PythonPluginLoader>> {
    let loader = Arc::new(PythonPluginLoader::new(
        crate::python::PythonRuntimeConfig::new(data_dir),
    ));
    registry.register_loader(Arc::clone(&loader) as Arc<dyn xiks_core::DynamicModuleLoader>);
    let module = Arc::new(CompatBridgeModule::new(Arc::clone(&loader)));
    registry
        .register_module(module, "builtin".into(), None, true)
        .await?;
    Ok(loader)
}
