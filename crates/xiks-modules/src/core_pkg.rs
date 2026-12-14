use crate::install_progress::InstallProgressTracker;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use xiks_core::module_source::{
    extract_flag_and_args, extract_force_and_args, fetch_http_bytes, file_name_from_url,
    has_extension, is_wasm_magic, looks_like_http_url, sanitize_file_name, save_module_bytes,
};
use xiks_core::rust_builder::{
    clone_and_build_wasm_with_progress, looks_like_git_repo_page, looks_like_git_url,
};
use xiks_core::{CoreError, HostBridge, HttpRequest, ModuleDriver, Result};
use xiks_types::{
    ArgSpec, BuiltinAction, ButtonStyle, CallbackEvent, Capability, CapabilitySet, CardField,
    CardStatus, CardView, CommandInvocation, CommandSpec, FlagSpec, ListEntry, LocalizedText,
    ModuleManifest, PagedListView, RichBuilder, UiButton, UiView,
};

const STORAGE_REPOS_KEY: &str = "repos";
const STORAGE_INSTALLED_KEY: &str = "installed";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RepoKind {
    GitHub,
    JsonIndex,
    HikkaFullTxt,
    LocalDir,
}

impl RepoKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::GitHub => "GitHub",
            Self::JsonIndex => "JSON Index",
            Self::HikkaFullTxt => "Hikka full.txt",
            Self::LocalDir => "Local",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InstallMode {
    Prebuilt,
    Source,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackageEntry {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default, alias = "desc")]
    pub description: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default, alias = "download_url", alias = "url")]
    pub file: Option<String>,
    #[serde(default)]
    pub src: Option<String>,
    #[serde(default)]
    pub rev: Option<String>,
    #[serde(default)]
    pub subdir: Option<String>,
    #[serde(default)]
    pub package: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub file_name: Option<String>,
}

impl PackageEntry {
    pub fn file_location(&self) -> Option<&str> {
        self.file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn src_location(&self) -> Option<&str> {
        self.src.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }

    pub fn has_both_sources(&self) -> bool {
        self.file_location().is_some() && self.src_location().is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoEntry {
    pub name: String,
    pub source: String,
    pub kind: RepoKind,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub packages: Vec<PackageEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledPkg {
    pub pkg_id: String,
    pub module_id: String,
    pub repo_name: String,
    pub version: String,
    pub kind: String,
    pub file_path: String,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub install_mode: Option<InstallMode>,
}

enum InstallPlan {
    NeedsChoice(UiView),
    Ready {
        repo_name: String,
        pkg: PackageEntry,
        mode: InstallMode,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum PkgCallbackAction {
    OpenRepos {
        page: u32,
    },
    RefreshAll,
    RefreshRepo {
        repo: String,
    },
    Browse {
        repo: Option<String>,
        query: String,
        page: u32,
    },
    Info {
        repo: String,
        pkg_id: String,
    },
    Install {
        repo: String,
        pkg_id: String,
        force: bool,
        #[serde(default)]
        mode: Option<InstallMode>,
    },
    Remove {
        pkg_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubRepoSpec {
    pub owner: String,
    pub repo: String,
    pub branch: Option<String>,
}

pub struct CorePkgModule {
    manifest: ModuleManifest,
}

impl Default for CorePkgModule {
    fn default() -> Self {
        Self::new()
    }
}

impl CorePkgModule {
    pub fn new() -> Self {
        let mut m = ModuleManifest::new("core.pkg", "Package Manager", env!("CARGO_PKG_VERSION"));
        m.author = "Xiks Core".into();
        m.category = "core".into();
        m.icon = Some("📦".into());
        m.description =
            LocalizedText::new("Connect package repositories and install WASM/Hikka modules").with(
                "ru",
                "Пакетный менеджер и репозитории модулей (GitHub / HTTP / локальные)",
            );
        m.capabilities = CapabilitySet::from_caps([
            Capability::InlineUi,
            Capability::Storage,
            Capability::TelegramRead,
            Capability::TelegramSend,
            Capability::TelegramMutate,
            Capability::Network,
            Capability::HostControl,
        ]);
        m.commands = vec![
            CommandSpec::new(
                "repo",
                LocalizedText::new("Manage package repositories (GitHub, JSON URL, full.txt, local)")
                    .with("ru", "Управление репозиториями пакетов (GitHub, HTTP JSON, full.txt, папки)"),
            )
            .with_aliases(["repos", "addrepo"])
            .with_usage("[list | add <source> [alias] | del <name> | update [name]]")
            .with_args([
                ArgSpec::optional(
                    "action",
                    LocalizedText::new("list | add | del | update (or repo URL directly)")
                        .with("ru", "Действие (list|add|del|update) или сразу источник репозитория"),
                ),
                ArgSpec::optional(
                    "source",
                    LocalizedText::new("owner/repo[@branch], HTTP URL, or local directory/json")
                        .with("ru", "owner/repo[@branch], URL или локальный путь"),
                ),
                ArgSpec::optional(
                    "alias",
                    LocalizedText::new("Optional repository alias").with("ru", "Короткое имя репозитория"),
                ),
            ]),
            CommandSpec::new(
                "pkg",
                LocalizedText::new("Browse, search, install, update, and remove modules from repos")
                    .with("ru", "Поиск, установка, обновление и удаление модулей из репозиториев"),
            )
            .with_aliases(["pkgs", "pm"])
            .with_usage(
                "[list | search <query> | info <pkg> | install [-f] [--src|--bin] <pkg> | update [pkg] | remove <pkg>]",
            )
            .with_flags([
                FlagSpec::switch(
                    "force",
                    Some('f'),
                    LocalizedText::new("Force reinstall or overwrite existing module")
                        .with("ru", "Принудительно переустановить / перезаписать модуль"),
                ),
                FlagSpec::switch(
                    "src",
                    None,
                    LocalizedText::new("Build module from Rust/Cargo source (`src`)")
                        .with("ru", "Собрать модуль локально из исходников (`src`)"),
                ),
                FlagSpec::switch(
                    "bin",
                    None,
                    LocalizedText::new("Download prebuilt binary (`file`)")
                        .with("ru", "Скачать готовый `.wasm` файл (`file`)"),
                ),
            ])
            .with_args([
                ArgSpec::optional(
                    "action",
                    LocalizedText::new("list | search | info | install | update | remove")
                        .with("ru", "Действие или ID пакета"),
                ),
                ArgSpec::optional(
                    "target",
                    LocalizedText::new("Package ID, repo/pkg, or search query")
                        .with("ru", "ID пакета, repo/pkg или строка поиска"),
                ),
            ]),
        ];
        Self { manifest: m }
    }

    fn cb_btn(
        label: impl Into<String>,
        id: impl Into<String>,
        action: PkgCallbackAction,
    ) -> UiButton {
        UiButton::callback(
            label,
            id,
            serde_json::to_string(&action).unwrap_or_else(|_| "{}".into()),
        )
    }

    fn load_repos(host: &HostBridge) -> Result<Vec<RepoEntry>> {
        match host.storage_get_raw(STORAGE_REPOS_KEY)? {
            Some(raw) => serde_json::from_str(&raw).map_err(CoreError::from),
            None => Ok(Vec::new()),
        }
    }

    fn save_repos(host: &HostBridge, repos: &[RepoEntry]) -> Result<()> {
        let json = serde_json::to_string(repos)?;
        host.storage_set_raw(STORAGE_REPOS_KEY, &json)
    }

    fn load_installed(host: &HostBridge) -> Result<Vec<InstalledPkg>> {
        match host.storage_get_raw(STORAGE_INSTALLED_KEY)? {
            Some(raw) => serde_json::from_str(&raw).map_err(CoreError::from),
            None => Ok(Vec::new()),
        }
    }

    fn save_installed(host: &HostBridge, installed: &[InstalledPkg]) -> Result<()> {
        let json = serde_json::to_string(installed)?;
        host.storage_set_raw(STORAGE_INSTALLED_KEY, &json)
    }

    async fn handle_repo_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        let args = &inv.args;
        let first = args.first().map(|s| s.to_lowercase());
        match first.as_deref() {
            None | Some("list" | "ls") => {
                let repos = Self::load_repos(host)?;
                let view = Self::build_repos_view(&repos, 0);
                host.emit_view(inv, view).await?;
            }
            Some("add") => {
                let source = args.get(1).ok_or_else(|| CoreError::Plugin {
                    module_id: self.manifest.id.clone(),
                    message: "укажите источник репозитория: repo add <owner/repo|url|path> [alias]"
                        .into(),
                })?;
                let alias = args.get(2).map(String::as_str);
                self.add_or_replace_repo(host, inv, source, alias).await?;
            }
            Some("del" | "rm" | "remove") => {
                let target = args.get(1).ok_or_else(|| CoreError::Plugin {
                    module_id: self.manifest.id.clone(),
                    message: "укажите имя репозитория: repo del <name>".into(),
                })?;
                let mut repos = Self::load_repos(host)?;
                let before = repos.len();
                repos.retain(|r| !r.name.eq_ignore_ascii_case(target) && r.source != *target);
                if repos.len() == before {
                    return Err(CoreError::Plugin {
                        module_id: self.manifest.id.clone(),
                        message: format!("репозиторий '{target}' не подключён"),
                    });
                }
                Self::save_repos(host, &repos)?;
                let rich = RichBuilder::new()
                    .text("🗑️ Репозиторий отключён: ")
                    .code(target)
                    .build();
                host.telegram_answer(&inv.message, &rich, Default::default())
                    .await?;
            }
            Some("update" | "refresh" | "sync") => {
                let target = args.get(1).map(String::as_str);
                let updated = self.refresh_repositories(host, target).await?;
                let total_pkgs: usize = updated.iter().map(|r| r.packages.len()).sum();
                let rich = RichBuilder::new()
                    .text("🔄 Обновлено репозиториев: ")
                    .bold(&updated.len().to_string())
                    .text(" • Доступно пакетов: ")
                    .code(&total_pkgs.to_string())
                    .build();
                host.telegram_answer(&inv.message, &rich, Default::default())
                    .await?;
            }
            Some(_) => {
                // Shorthand: `.addrepo owner/repo [alias]` or `.repo https://... [alias]`
                let source = &args[0];
                let alias = args.get(1).map(String::as_str);
                self.add_or_replace_repo(host, inv, source, alias).await?;
            }
        }
        Ok(())
    }

    async fn add_or_replace_repo(
        &self,
        host: &HostBridge,
        inv: &CommandInvocation,
        source: &str,
        alias: Option<&str>,
    ) -> Result<()> {
        let mut entry = fetch_repo_index(host, source, alias).await?;
        if let Some(custom_name) = alias.map(str::trim).filter(|s| !s.is_empty()) {
            entry.name = sanitize_file_name(custom_name, None, &entry.name);
        }

        let mut repos = Self::load_repos(host)?;
        if let Some(existing) = repos
            .iter_mut()
            .find(|r| r.name.eq_ignore_ascii_case(&entry.name) || r.source == entry.source)
        {
            *existing = entry.clone();
        } else {
            repos.push(entry.clone());
        }
        Self::save_repos(host, &repos)?;

        let mut rich = RichBuilder::new();
        rich.text("✅ Подключён репозиторий ")
            .bold(&entry.name)
            .text(" [")
            .code(entry.kind.label())
            .text("]")
            .newline()
            .text("📦 Пакетов: ")
            .code(&entry.packages.len().to_string());
        if !entry.description.is_empty() {
            rich.newline().italic(&entry.description);
        }
        host.telegram_answer(&inv.message, &rich.build(), Default::default())
            .await?;
        Ok(())
    }

    async fn refresh_repositories(
        &self,
        host: &HostBridge,
        only_name: Option<&str>,
    ) -> Result<Vec<RepoEntry>> {
        let mut repos = Self::load_repos(host)?;
        if repos.is_empty() {
            return Err(CoreError::Plugin {
                module_id: self.manifest.id.clone(),
                message: "нет подключённых репозиториев (используйте .repo add <source>)".into(),
            });
        }
        let mut touched = false;
        let mut last_err = None;
        let mut ok_count = 0usize;

        for repo in &mut repos {
            if let Some(target) = only_name
                && !repo.name.eq_ignore_ascii_case(target)
            {
                continue;
            }
            touched = true;
            match fetch_repo_index(host, &repo.source, Some(&repo.name)).await {
                Ok(fresh) => {
                    repo.packages = fresh.packages;
                    if !fresh.description.is_empty() {
                        repo.description = fresh.description;
                    }
                    ok_count += 1;
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        if !touched && let Some(target) = only_name {
            return Err(CoreError::Plugin {
                module_id: self.manifest.id.clone(),
                message: format!("репозиторий '{target}' не найден"),
            });
        }
        if ok_count == 0
            && let Some(err) = last_err
        {
            return Err(err);
        }
        Self::save_repos(host, &repos)?;
        Ok(repos)
    }

    async fn handle_pkg_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        let (force, mode, positional) = extract_pkg_options(inv)?;
        let sub = positional.first().map(|s| s.to_lowercase());
        match sub.as_deref() {
            None | Some("list" | "ls") => {
                let repos = Self::load_repos(host)?;
                let installed = Self::load_installed(host)?;
                let repo_filter = positional.get(1).cloned();
                let view =
                    Self::build_packages_view(&repos, &installed, repo_filter.as_deref(), "", 0);
                host.emit_view(inv, view).await?;
            }
            Some("search" | "find") => {
                let query = positional.get(1..).map(|s| s.join(" ")).unwrap_or_default();
                let repos = Self::load_repos(host)?;
                let installed = Self::load_installed(host)?;
                let view = Self::build_packages_view(&repos, &installed, None, &query, 0);
                host.emit_view(inv, view).await?;
            }
            Some("info" | "show") => {
                let target = positional.get(1).ok_or_else(|| CoreError::Plugin {
                    module_id: self.manifest.id.clone(),
                    message: "укажите ID пакета: pkg info <pkg_id>".into(),
                })?;
                let repos = Self::load_repos(host)?;
                let installed = Self::load_installed(host)?;
                let (repo, pkg) = find_package(&repos, target)?;
                let inst = find_installed_for(&installed, &pkg.id);
                let view = Self::build_package_card(repo, pkg, inst);
                host.emit_view(inv, view).await?;
            }
            Some("install" | "add" | "i") => {
                let target = positional.get(1).ok_or_else(|| CoreError::Plugin {
                    module_id: self.manifest.id.clone(),
                    message: "укажите пакет для установки: pkg install [-f] [--src|--bin] <pkg_id>"
                        .into(),
                })?;
                match self.resolve_install_plan(host, target, force, mode)? {
                    InstallPlan::NeedsChoice(choice_view) => {
                        host.emit_view(inv, choice_view).await?;
                    }
                    InstallPlan::Ready {
                        repo_name,
                        pkg,
                        mode: resolved_mode,
                    } => {
                        let tracker = InstallProgressTracker::start_chat(
                            host,
                            inv,
                            format!("Установка {}", pkg.id),
                            Some(format!("{repo_name}/{}", pkg.id)),
                            "Подготовка к установке…",
                        )
                        .await?;
                        match self
                            .execute_install_plan(
                                host,
                                repo_name,
                                pkg,
                                force,
                                resolved_mode,
                                Some(&tracker),
                            )
                            .await
                        {
                            Ok((record, manifest)) => {
                                let mode_label = match record.install_mode {
                                    Some(InstallMode::Source) => "собрано из src",
                                    _ => "скачано",
                                };
                                if inv.piped {
                                    let rich = RichBuilder::new()
                                        .text("✅ Пакет установлен (")
                                        .text(mode_label)
                                        .text("): ")
                                        .bold(&manifest.name)
                                        .text(" (")
                                        .code(&record.pkg_id)
                                        .text(")")
                                        .newline()
                                        .text("📦 Модуль: ")
                                        .code(&record.module_id)
                                        .text(" • Файл: ")
                                        .code(&record.file_path)
                                        .build();
                                    host.telegram_answer(&inv.message, &rich, Default::default())
                                        .await?;
                                } else {
                                    tracker
                                        .finish_success(
                                            format!(
                                                "Пакет установлен ({mode_label}): {}",
                                                manifest.name
                                            ),
                                            vec![
                                                ("🆔 Пакет".into(), record.pkg_id, true),
                                                ("📦 Модуль".into(), record.module_id, true),
                                                ("📁 Файл".into(), record.file_path, true),
                                            ],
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
                }
            }
            Some("update" | "upgrade") => {
                let target = positional.get(1).map(String::as_str);
                let tracker = InstallProgressTracker::start_chat(
                    host,
                    inv,
                    "Обновление пакетов",
                    target.map(str::to_string),
                    "Обновляю индексы репозиториев…",
                )
                .await?;
                match self
                    .update_packages(host, target, force, mode, Some(&tracker))
                    .await
                {
                    Ok(updated) => {
                        if inv.piped {
                            let rich = if updated.is_empty() {
                                RichBuilder::new()
                                    .text("✨ Все установленные пакеты уже актуальны.")
                                    .build()
                            } else {
                                RichBuilder::new()
                                    .text("🔄 Обновлено пакетов (")
                                    .bold(&updated.len().to_string())
                                    .text("): ")
                                    .code(&updated.join(", "))
                                    .build()
                            };
                            host.telegram_answer(&inv.message, &rich, Default::default())
                                .await?;
                        } else if updated.is_empty() {
                            tracker
                                .finish_success(
                                    "Все установленные пакеты уже актуальны.",
                                    Vec::new(),
                                )
                                .await?;
                        } else {
                            tracker
                                .finish_success(
                                    format!("Обновлено пакетов: {}", updated.len()),
                                    vec![("📦 Пакеты".into(), updated.join(", "), true)],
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
            Some("remove" | "rm" | "uninstall" | "del") => {
                let target = positional.get(1).ok_or_else(|| CoreError::Plugin {
                    module_id: self.manifest.id.clone(),
                    message: "укажите ID пакета: pkg remove <pkg_id>".into(),
                })?;
                let removed = self.remove_package(host, target).await?;
                let rich = RichBuilder::new()
                    .text("🗑️ Пакет удалён: ")
                    .bold(&removed.pkg_id)
                    .text(" (модуль ")
                    .code(&removed.module_id)
                    .text(")")
                    .build();
                host.telegram_answer(&inv.message, &rich, Default::default())
                    .await?;
            }
            Some(_) => {
                // Shorthand: `.pkg <pkg_id>` inspects card or searches matching packages.
                let query = positional.join(" ");
                let repos = Self::load_repos(host)?;
                let installed = Self::load_installed(host)?;
                let view = match find_package(&repos, &query) {
                    Ok((repo, pkg)) => {
                        Self::build_package_card(repo, pkg, find_installed_for(&installed, &pkg.id))
                    }
                    Err(_) => Self::build_packages_view(&repos, &installed, None, &query, 0),
                };
                host.emit_view(inv, view).await?;
            }
        }
        Ok(())
    }

    fn resolve_install_plan(
        &self,
        host: &HostBridge,
        query: &str,
        force: bool,
        requested_mode: Option<InstallMode>,
    ) -> Result<InstallPlan> {
        let repos = Self::load_repos(host)?;
        let (repo, pkg) = find_package(&repos, query)?;
        let repo_name = repo.name.clone();
        let pkg = pkg.clone();

        let effective_mode = match requested_mode {
            Some(InstallMode::Prebuilt) => {
                if pkg.file_location().is_none() {
                    return Err(CoreError::Plugin {
                        module_id: pkg.id.clone(),
                        message: format!(
                            "у пакета '{}' не указано поле 'file' для скачивания готового файла",
                            pkg.id
                        ),
                    });
                }
                InstallMode::Prebuilt
            }
            Some(InstallMode::Source) => {
                if pkg.src_location().is_none() {
                    return Err(CoreError::Plugin {
                        module_id: pkg.id.clone(),
                        message: format!(
                            "у пакета '{}' не указано поле 'src' для локальной сборки",
                            pkg.id
                        ),
                    });
                }
                InstallMode::Source
            }
            None => {
                if pkg.has_both_sources() {
                    return Ok(InstallPlan::NeedsChoice(Self::build_install_choice_card(
                        repo, &pkg, force,
                    )));
                }
                if pkg.file_location().is_some() {
                    InstallMode::Prebuilt
                } else if pkg.src_location().is_some() {
                    InstallMode::Source
                } else {
                    return Err(CoreError::Plugin {
                        module_id: pkg.id.clone(),
                        message: format!(
                            "некорректный манифест: у пакета '{}' отсутствуют 'file' и 'src'",
                            pkg.id
                        ),
                    });
                }
            }
        };

        Ok(InstallPlan::Ready {
            repo_name,
            pkg,
            mode: effective_mode,
        })
    }

    async fn execute_install_plan(
        &self,
        host: &HostBridge,
        repo_name: String,
        pkg: PackageEntry,
        force: bool,
        effective_mode: InstallMode,
        tracker: Option<&InstallProgressTracker>,
    ) -> Result<(InstalledPkg, ModuleManifest)> {
        let (bytes, ext, raw_file_name, source_sha) = match effective_mode {
            InstallMode::Prebuilt => {
                let loc = pkg.file_location().expect("checked file location");
                let (bytes, suggested_name) = if looks_like_http_url(loc) {
                    if let Some(t) = tracker {
                        t.step(format!("Скачиваю файл: {loc}…")).await;
                    }
                    fetch_http_bytes(host, loc).await?
                } else {
                    if let Some(t) = tracker {
                        t.step(format!("Читаю файл: {loc}…")).await;
                    }
                    let data = std::fs::read(loc).map_err(|e| CoreError::Plugin {
                        module_id: pkg.id.clone(),
                        message: format!("не удалось прочитать пакет '{loc}': {e}"),
                    })?;
                    let fname = Path::new(loc)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .map(str::to_string);
                    (data, fname)
                };

                if let Some(t) = tracker {
                    t.step("Проверяю SHA-256 пакета…").await;
                }
                let digest_hex = sha256_hex(&bytes);
                if let Some(expected) = pkg
                    .sha256
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && !digest_hex.eq_ignore_ascii_case(expected)
                {
                    return Err(CoreError::AccessDenied {
                        reason: format!(
                            "SHA-256 не совпадает для пакета '{}': ожидалось {expected}, получено {digest_hex}",
                            pkg.id
                        ),
                    });
                }

                let ext = resolve_package_extension(&pkg, suggested_name.as_deref(), &bytes);
                let raw_name = pkg
                    .file_name
                    .as_deref()
                    .or(suggested_name.as_deref())
                    .or_else(|| file_name_from_url_or_path(loc))
                    .unwrap_or(&pkg.id)
                    .to_string();
                (bytes, ext, raw_name, Some(digest_hex))
            }
            InstallMode::Source => {
                let src_loc = pkg
                    .src_location()
                    .expect("checked src location")
                    .to_string();
                let info = host.core_info();
                let data_root = if info.data_dir.trim().is_empty() {
                    "data".to_string()
                } else {
                    info.data_dir
                };
                let rev = pkg.rev.clone();
                let subdir = pkg.subdir.clone();
                let package = pkg.package.clone();
                let built = if let Some(t) = tracker {
                    t.step("Готовлю сборку из исходников…").await;
                    t.track_build(|tx| async move {
                        clone_and_build_wasm_with_progress(
                            Path::new(&data_root),
                            &src_loc,
                            rev.as_deref(),
                            subdir.as_deref(),
                            package.as_deref(),
                            tx.as_ref(),
                        )
                        .await
                    })
                    .await?
                } else {
                    clone_and_build_wasm_with_progress(
                        Path::new(&data_root),
                        &src_loc,
                        rev.as_deref(),
                        subdir.as_deref(),
                        package.as_deref(),
                        None,
                    )
                    .await?
                };
                let raw_name = pkg.file_name.clone().unwrap_or(built.suggested_file_name);
                let digest_hex = sha256_hex(&built.bytes);
                (built.bytes, ".wasm", raw_name, Some(digest_hex))
            }
        };

        let file_name = sanitize_file_name(&raw_file_name, Some(ext), &pkg.id);

        let plugins_dir = host.core_info().plugins_dir;
        let target_dir = if plugins_dir.trim().is_empty() {
            "plugins"
        } else {
            plugins_dir.as_str()
        };
        let existed_before = Path::new(target_dir).join(&file_name).exists();

        let mut installed = Self::load_installed(host)?;
        let replacing_existing = force
            || installed
                .iter()
                .any(|i| i.pkg_id.eq_ignore_ascii_case(&pkg.id));

        if let Some(t) = tracker {
            t.step(format!("Сохраняю модуль {file_name}…")).await;
        }
        let saved_path = save_module_bytes(&plugins_dir, &file_name, &bytes, replacing_existing)?;
        let saved_str = saved_path.to_string_lossy().to_string();

        if let Some(t) = tracker {
            t.step("Загружаю модуль в runtime…").await;
        }
        let reg = host.registry()?;
        let manifest = match reg
            .load_location_with_options(&saved_str, None, replacing_existing)
            .await
        {
            Ok(m) => m,
            Err(err) => {
                if !existed_before {
                    let _ = std::fs::remove_file(&saved_path);
                }
                return Err(err);
            }
        };

        let record = InstalledPkg {
            pkg_id: pkg.id.clone(),
            module_id: manifest.id.clone(),
            repo_name,
            version: if pkg.version.is_empty() {
                manifest.version.clone()
            } else {
                pkg.version.clone()
            },
            kind: if ext == ".wasm" {
                "wasm".into()
            } else {
                "python".into()
            },
            file_path: saved_str,
            sha256: source_sha,
            install_mode: Some(effective_mode),
        };

        if let Some(slot) = installed
            .iter_mut()
            .find(|i| i.pkg_id.eq_ignore_ascii_case(&record.pkg_id))
        {
            *slot = record.clone();
        } else {
            installed.push(record.clone());
        }
        Self::save_installed(host, &installed)?;
        Ok((record, manifest))
    }

    async fn update_packages(
        &self,
        host: &HostBridge,
        only_pkg: Option<&str>,
        force: bool,
        explicit_mode: Option<InstallMode>,
        tracker: Option<&InstallProgressTracker>,
    ) -> Result<Vec<String>> {
        let repos = self.refresh_repositories(host, None).await?;
        let installed = Self::load_installed(host)?;
        if installed.is_empty() {
            return Ok(Vec::new());
        }

        if let Some(t) = tracker {
            t.step("Проверяю версии установленных пакетов…").await;
        }

        let mut updated = Vec::new();
        for inst in &installed {
            if let Some(target) = only_pkg
                && !inst.pkg_id.eq_ignore_ascii_case(target)
                && !inst.module_id.eq_ignore_ascii_case(target)
            {
                continue;
            }
            let Ok((repo_ref, pkg)) =
                find_package(&repos, &format!("{}/{}", inst.repo_name, inst.pkg_id))
                    .or_else(|_| find_package(&repos, &inst.pkg_id))
            else {
                continue;
            };
            let needs_update = force
                || (!pkg.version.is_empty() && pkg.version != inst.version)
                || pkg
                    .sha256
                    .as_deref()
                    .zip(inst.sha256.as_deref())
                    .is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b));
            if needs_update {
                let mode = explicit_mode.or(inst.install_mode).or_else(|| {
                    if pkg.has_both_sources() {
                        Some(InstallMode::Prebuilt)
                    } else {
                        None
                    }
                });
                let target_ref = format!("{}/{}", inst.repo_name, pkg.id);
                if let InstallPlan::Ready {
                    repo_name,
                    pkg: resolved_pkg,
                    mode: resolved_mode,
                } = self.resolve_install_plan(host, &target_ref, true, mode)?
                {
                    if let Some(t) = tracker {
                        t.step(format!(
                            "Обновляю {} (из {})…",
                            resolved_pkg.id, repo_ref.name
                        ))
                        .await;
                    }
                    self.execute_install_plan(
                        host,
                        repo_name,
                        resolved_pkg,
                        true,
                        resolved_mode,
                        tracker,
                    )
                    .await?;
                    updated.push(pkg.id.clone());
                }
            }
        }
        Ok(updated)
    }

    async fn remove_package(&self, host: &HostBridge, target: &str) -> Result<InstalledPkg> {
        let mut installed = Self::load_installed(host)?;
        let idx = installed
            .iter()
            .position(|i| {
                i.pkg_id.eq_ignore_ascii_case(target) || i.module_id.eq_ignore_ascii_case(target)
            })
            .ok_or_else(|| CoreError::Plugin {
                module_id: self.manifest.id.clone(),
                message: format!("пакет '{target}' не числится среди установленных через .pkg"),
            })?;
        let record = installed.remove(idx);

        let reg = host.registry()?;
        let _ = reg.unload_module(&record.module_id).await;

        let path = Path::new(&record.file_path);
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        Self::save_installed(host, &installed)?;
        Ok(record)
    }

    fn build_repos_view(repos: &[RepoEntry], page: u32) -> UiView {
        let items: Vec<ListEntry> = repos
            .iter()
            .map(|r| ListEntry {
                title: format!("{} [{}]", r.name, r.kind.label()),
                subtitle: Some(format!("{} пакета(ов) • {}", r.packages.len(), r.source)),
                badge: Some("🗂️".into()),
                button: Some(Self::cb_btn(
                    format!("📂 {}", r.name),
                    "browse",
                    PkgCallbackAction::Browse {
                        repo: Some(r.name.clone()),
                        query: String::new(),
                        page: 0,
                    },
                )),
            })
            .collect();

        let extra_rows = vec![vec![
            Self::cb_btn(
                "🔄 Обновить все",
                "refresh_all",
                PkgCallbackAction::RefreshAll,
            )
            .with_style(ButtonStyle::Primary),
            Self::cb_btn(
                "📦 Все пакеты",
                "browse_all",
                PkgCallbackAction::Browse {
                    repo: None,
                    query: String::new(),
                    page: 0,
                },
            ),
        ]];

        let header = if repos.is_empty() {
            Some(xiks_types::RichText::plain(
                "Нет подключённых репозиториев. Добавьте через `.repo add <owner/repo|url|path>`.",
            ))
        } else {
            Some(xiks_types::RichText::plain(format!(
                "Подключено репозиториев: {}",
                repos.len()
            )))
        };

        UiView::PagedList(PagedListView {
            title: "🗂️ Репозитории Xiks".into(),
            header,
            items,
            page,
            per_page: 6,
            extra_rows,
            columns: 2,
        })
    }

    fn build_packages_view(
        repos: &[RepoEntry],
        installed: &[InstalledPkg],
        repo_filter: Option<&str>,
        query: &str,
        page: u32,
    ) -> UiView {
        let q_lower = query.trim().to_ascii_lowercase();
        let mut items = Vec::new();

        for repo in repos {
            if let Some(rf) = repo_filter
                && !repo.name.eq_ignore_ascii_case(rf)
            {
                continue;
            }
            for pkg in &repo.packages {
                if !q_lower.is_empty() {
                    let hay = format!(
                        "{} {} {} {} {}",
                        pkg.id,
                        pkg.name,
                        pkg.description,
                        pkg.author,
                        pkg.tags.join(" ")
                    )
                    .to_ascii_lowercase();
                    if !hay.contains(&q_lower) {
                        continue;
                    }
                }
                let is_installed = installed
                    .iter()
                    .any(|i| i.pkg_id.eq_ignore_ascii_case(&pkg.id));
                let badge = if is_installed {
                    "✅"
                } else if is_python_pkg(pkg) {
                    "🐍"
                } else {
                    "🦀"
                };
                let display_name = if pkg.name.is_empty() {
                    pkg.id.as_str()
                } else {
                    pkg.name.as_str()
                };
                let ver = if pkg.version.is_empty() {
                    "latest"
                } else {
                    pkg.version.as_str()
                };
                let desc = if pkg.description.is_empty() {
                    repo.name.as_str()
                } else {
                    pkg.description.as_str()
                };
                items.push(ListEntry {
                    title: format!("{display_name} ({}) • v{ver}", pkg.id),
                    subtitle: Some(format!("[{}] {desc}", repo.name)),
                    badge: Some(badge.into()),
                    button: Some(Self::cb_btn(
                        format!("{badge} {}", pkg.id),
                        "info",
                        PkgCallbackAction::Info {
                            repo: repo.name.clone(),
                            pkg_id: pkg.id.clone(),
                        },
                    )),
                });
            }
        }

        let title = match (repo_filter, q_lower.is_empty()) {
            (Some(r), _) => format!("📦 Пакеты • {r}"),
            (None, false) => format!("🔍 Поиск: {query}"),
            (None, true) => "📦 Каталог пакетов".into(),
        };
        let header = if repos.is_empty() {
            Some(xiks_types::RichText::plain(
                "Нет подключённых репозиториев. Подключите через `.repo add <source>`.",
            ))
        } else if items.is_empty() {
            Some(xiks_types::RichText::plain(
                "Подходящих пакетов не найдено.",
            ))
        } else {
            Some(xiks_types::RichText::plain(format!(
                "Найдено пакетов: {}",
                items.len()
            )))
        };

        UiView::PagedList(PagedListView {
            title,
            header,
            items,
            page,
            per_page: 6,
            extra_rows: vec![vec![
                Self::cb_btn(
                    "🗂️ Репозитории",
                    "open_repos",
                    PkgCallbackAction::OpenRepos { page: 0 },
                ),
                Self::cb_btn(
                    "🔄 Обновить индексы",
                    "refresh_all",
                    PkgCallbackAction::RefreshAll,
                ),
            ]],
            columns: 2,
        })
    }

    fn build_package_card(
        repo: &RepoEntry,
        pkg: &PackageEntry,
        installed: Option<&InstalledPkg>,
    ) -> UiView {
        let title_name = if pkg.name.is_empty() {
            &pkg.id
        } else {
            &pkg.name
        };
        let kind_label = if pkg.has_both_sources() {
            "WASM (.wasm) + Исходники (Cargo)"
        } else if pkg.src_location().is_some() {
            "Исходники Rust/Cargo (.wasm)"
        } else if is_python_pkg(pkg) {
            "Python / Hikka (.py)"
        } else {
            "WASM Component (.wasm)"
        };

        let mut fields = vec![
            CardField {
                label: "ID пакета".into(),
                value: pkg.id.clone(),
                code: true,
            },
            CardField {
                label: "Репозиторий".into(),
                value: format!("{} ({})", repo.name, repo.kind.label()),
                code: false,
            },
            CardField {
                label: "Тип".into(),
                value: kind_label.into(),
                code: false,
            },
            CardField {
                label: "Версия".into(),
                value: if pkg.version.is_empty() {
                    "latest".into()
                } else {
                    pkg.version.clone()
                },
                code: true,
            },
        ];
        if !pkg.author.is_empty() {
            fields.push(CardField {
                label: "Автор".into(),
                value: pkg.author.clone(),
                code: false,
            });
        }
        if !pkg.requires.is_empty() {
            fields.push(CardField {
                label: "Зависимости".into(),
                value: pkg.requires.join(", "),
                code: true,
            });
        }
        fields.push(CardField {
            label: "Статус".into(),
            value: match installed {
                Some(inst) => format!("Установлен ({})", inst.module_id),
                None => "Не установлен".into(),
            },
            code: installed.is_some(),
        });

        let action_row = match installed {
            Some(_) => vec![
                Self::cb_btn(
                    "🔄 Переустановить",
                    "reinstall",
                    PkgCallbackAction::Install {
                        repo: repo.name.clone(),
                        pkg_id: pkg.id.clone(),
                        force: true,
                        mode: None,
                    },
                )
                .with_style(ButtonStyle::Primary),
                Self::cb_btn(
                    "🗑️ Удалить",
                    "remove",
                    PkgCallbackAction::Remove {
                        pkg_id: pkg.id.clone(),
                    },
                )
                .with_style(ButtonStyle::Danger),
            ],
            None => vec![
                Self::cb_btn(
                    if pkg.file_location().is_none() && pkg.src_location().is_some() {
                        "🛠️ Собрать и установить"
                    } else {
                        "⬇️ Установить"
                    },
                    "install",
                    PkgCallbackAction::Install {
                        repo: repo.name.clone(),
                        pkg_id: pkg.id.clone(),
                        force: false,
                        mode: None,
                    },
                )
                .with_style(ButtonStyle::Success),
            ],
        };

        let nav_row = vec![
            Self::cb_btn(
                "⬅️ Каталог",
                "catalog",
                PkgCallbackAction::Browse {
                    repo: Some(repo.name.clone()),
                    query: String::new(),
                    page: 0,
                },
            ),
            UiButton::builtin("✖️ Закрыть", BuiltinAction::Close).with_style(ButtonStyle::Danger),
        ];

        let mut details = RichBuilder::new();
        if let Some(f) = pkg.file_location() {
            details.text("file: ").code(f).newline();
        }
        if let Some(s) = pkg.src_location() {
            details.text("src: ").code(s);
            if let Some(sub) = pkg.subdir.as_deref().filter(|v| !v.is_empty()) {
                details.text(" (subdir: ").code(sub).text(")");
            }
            if let Some(rev) = pkg.rev.as_deref().filter(|v| !v.is_empty()) {
                details.text(" @ ").code(rev);
            }
            details.newline();
        }

        UiView::Card(CardView {
            title: format!("📦 {title_name}"),
            status: if installed.is_some() {
                CardStatus::Success
            } else {
                CardStatus::Info
            },
            description: if pkg.description.is_empty() {
                None
            } else {
                Some(xiks_types::RichText::plain(&pkg.description))
            },
            fields,
            collapsible_details: Some(details.build()),
            rows: vec![action_row, nav_row],
        })
    }

    fn build_install_choice_card(repo: &RepoEntry, pkg: &PackageEntry, force: bool) -> UiView {
        let title_name = if pkg.name.is_empty() {
            &pkg.id
        } else {
            &pkg.name
        };
        let mut fields = Vec::new();
        if let Some(f) = pkg.file_location() {
            fields.push(CardField {
                label: "Готовый файл (file)".into(),
                value: f.to_string(),
                code: true,
            });
        }
        if let Some(s) = pkg.src_location() {
            fields.push(CardField {
                label: "Исходники (src)".into(),
                value: s.to_string(),
                code: true,
            });
        }

        let desc = RichBuilder::new()
            .text("Для пакета ")
            .code(&pkg.id)
            .text(" доступны оба способа установки. Скачать готовый ")
            .code(".wasm")
            .text(" или собрать локально из исходников?")
            .build();
        let hint = RichBuilder::new()
            .text("CLI-флаги: ")
            .code(&format!("pkg install --bin {}", pkg.id))
            .text(" или ")
            .code(&format!("pkg install --src {}", pkg.id))
            .build();

        UiView::Card(CardView {
            title: format!("📦 Установка: {title_name}"),
            status: CardStatus::Warning,
            description: Some(desc),
            fields,
            collapsible_details: Some(hint),
            rows: vec![
                vec![
                    Self::cb_btn(
                        "⬇️ Скачать .wasm",
                        "choose_bin",
                        PkgCallbackAction::Install {
                            repo: repo.name.clone(),
                            pkg_id: pkg.id.clone(),
                            force,
                            mode: Some(InstallMode::Prebuilt),
                        },
                    )
                    .with_style(ButtonStyle::Primary),
                    Self::cb_btn(
                        "🛠️ Собрать из исходников",
                        "choose_src",
                        PkgCallbackAction::Install {
                            repo: repo.name.clone(),
                            pkg_id: pkg.id.clone(),
                            force,
                            mode: Some(InstallMode::Source),
                        },
                    )
                    .with_style(ButtonStyle::Success),
                ],
                vec![
                    Self::cb_btn(
                        "⬅️ К пакету",
                        "back_info",
                        PkgCallbackAction::Info {
                            repo: repo.name.clone(),
                            pkg_id: pkg.id.clone(),
                        },
                    ),
                    UiButton::builtin("✖️ Закрыть", BuiltinAction::Close)
                        .with_style(ButtonStyle::Danger),
                ],
            ],
        })
    }
}

#[async_trait]
impl ModuleDriver for CorePkgModule {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    async fn on_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        match inv.command.as_str() {
            "repo" | "repos" | "addrepo" => self.handle_repo_command(host, inv).await,
            "pkg" | "pkgs" | "pm" => self.handle_pkg_command(host, inv).await,
            _ => Ok(()),
        }
    }

    async fn on_callback(&self, host: &HostBridge, cb: &CallbackEvent) -> Result<()> {
        #[derive(Deserialize)]
        struct CallbackEnvelope {
            #[allow(dead_code)]
            id: String,
            payload: String,
        }
        let action: PkgCallbackAction = match serde_json::from_str::<CallbackEnvelope>(&cb.payload)
        {
            Ok(env) => serde_json::from_str(&env.payload)?,
            Err(_) => serde_json::from_str(&cb.payload)?,
        };
        match action {
            PkgCallbackAction::OpenRepos { page } => {
                let repos = Self::load_repos(host)?;
                host.ui_edit_view(&cb.session_id, Self::build_repos_view(&repos, page))
                    .await?;
                host.ui_answer_callback(&cb.callback_id, None, false)
                    .await?;
            }
            PkgCallbackAction::RefreshAll => {
                let repos = self.refresh_repositories(host, None).await?;
                host.ui_edit_view(&cb.session_id, Self::build_repos_view(&repos, 0))
                    .await?;
                host.ui_answer_callback(&cb.callback_id, Some("Индексы обновлены"), false)
                    .await?;
            }
            PkgCallbackAction::RefreshRepo { repo } => {
                let repos = self.refresh_repositories(host, Some(&repo)).await?;
                let installed = Self::load_installed(host)?;
                host.ui_edit_view(
                    &cb.session_id,
                    Self::build_packages_view(&repos, &installed, Some(&repo), "", 0),
                )
                .await?;
                host.ui_answer_callback(&cb.callback_id, Some("Репозиторий обновлён"), false)
                    .await?;
            }
            PkgCallbackAction::Browse { repo, query, page } => {
                let repos = Self::load_repos(host)?;
                let installed = Self::load_installed(host)?;
                host.ui_edit_view(
                    &cb.session_id,
                    Self::build_packages_view(&repos, &installed, repo.as_deref(), &query, page),
                )
                .await?;
                host.ui_answer_callback(&cb.callback_id, None, false)
                    .await?;
            }
            PkgCallbackAction::Info { repo, pkg_id } => {
                let repos = Self::load_repos(host)?;
                let installed = Self::load_installed(host)?;
                let (repo_ref, pkg) = find_package(&repos, &format!("{repo}/{pkg_id}"))
                    .or_else(|_| find_package(&repos, &pkg_id))?;
                let card = Self::build_package_card(
                    repo_ref,
                    pkg,
                    find_installed_for(&installed, &pkg.id),
                );
                host.ui_edit_view(&cb.session_id, card).await?;
                host.ui_answer_callback(&cb.callback_id, None, false)
                    .await?;
            }
            PkgCallbackAction::Install {
                repo,
                pkg_id,
                force,
                mode,
            } => {
                let target = format!("{repo}/{pkg_id}");
                match self.resolve_install_plan(host, &target, force, mode)? {
                    InstallPlan::NeedsChoice(choice_view) => {
                        host.ui_edit_view(&cb.session_id, choice_view).await?;
                        host.ui_answer_callback(
                            &cb.callback_id,
                            Some("Выберите способ установки"),
                            false,
                        )
                        .await?;
                    }
                    InstallPlan::Ready {
                        repo_name,
                        pkg,
                        mode: resolved_mode,
                    } => {
                        let back_buttons = vec![Self::cb_btn(
                            "⬅️ К пакету",
                            "back_info",
                            PkgCallbackAction::Info {
                                repo: repo_name.clone(),
                                pkg_id: pkg.id.clone(),
                            },
                        )];
                        let tracker = InstallProgressTracker::start_inline_card(
                            host,
                            &cb.session_id,
                            format!("Установка {}", pkg.id),
                            Some(format!("{repo_name}/{}", pkg.id)),
                            "Подготовка к установке…",
                            back_buttons,
                        )
                        .await?;
                        match self
                            .execute_install_plan(
                                host,
                                repo_name,
                                pkg,
                                force,
                                resolved_mode,
                                Some(&tracker),
                            )
                            .await
                        {
                            Ok((record, _)) => {
                                let repos = Self::load_repos(host)?;
                                let (repo_ref, pkg_ref) = find_package(&repos, &target)
                                    .or_else(|_| find_package(&repos, &pkg_id))?;
                                let card =
                                    Self::build_package_card(repo_ref, pkg_ref, Some(&record));
                                host.ui_edit_view(&cb.session_id, card).await?;
                                host.ui_answer_callback(
                                    &cb.callback_id,
                                    Some("Пакет установлен"),
                                    false,
                                )
                                .await?;
                            }
                            Err(err) => {
                                let _ = tracker.finish_error(&err).await;
                                let _ = host
                                    .ui_answer_callback(
                                        &cb.callback_id,
                                        Some(&err.to_string()),
                                        true,
                                    )
                                    .await;
                            }
                        }
                    }
                }
            }
            PkgCallbackAction::Remove { pkg_id } => {
                let _ = self.remove_package(host, &pkg_id).await?;
                let repos = Self::load_repos(host)?;
                if let Ok((repo_ref, pkg)) = find_package(&repos, &pkg_id) {
                    let card = Self::build_package_card(repo_ref, pkg, None);
                    host.ui_edit_view(&cb.session_id, card).await?;
                } else {
                    let installed = Self::load_installed(host)?;
                    host.ui_edit_view(
                        &cb.session_id,
                        Self::build_packages_view(&repos, &installed, None, "", 0),
                    )
                    .await?;
                }
                host.ui_answer_callback(&cb.callback_id, Some("Пакет удалён"), false)
                    .await?;
            }
        }
        Ok(())
    }
}

fn find_installed_for<'a>(installed: &'a [InstalledPkg], pkg_id: &str) -> Option<&'a InstalledPkg> {
    installed
        .iter()
        .find(|i| i.pkg_id.eq_ignore_ascii_case(pkg_id))
}

fn find_package<'a>(
    repos: &'a [RepoEntry],
    query: &str,
) -> Result<(&'a RepoEntry, &'a PackageEntry)> {
    let trimmed = query.trim();
    if let Some((repo_part, pkg_part)) = trimmed.split_once('/')
        && let Some(repo) = repos
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(repo_part))
        && let Some(pkg) = repo
            .packages
            .iter()
            .find(|p| p.id.eq_ignore_ascii_case(pkg_part) || p.name.eq_ignore_ascii_case(pkg_part))
    {
        return Ok((repo, pkg));
    }

    for repo in repos {
        if let Some(pkg) = repo
            .packages
            .iter()
            .find(|p| p.id.eq_ignore_ascii_case(trimmed))
        {
            return Ok((repo, pkg));
        }
    }
    for repo in repos {
        if let Some(pkg) = repo
            .packages
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(trimmed))
        {
            return Ok((repo, pkg));
        }
    }
    Err(CoreError::Plugin {
        module_id: "core.pkg".into(),
        message: format!("пакет '{query}' не найден в подключённых репозиториях"),
    })
}

fn extract_pkg_options(
    inv: &CommandInvocation,
) -> Result<(bool, Option<InstallMode>, Vec<String>)> {
    let (_, after_force) = extract_force_and_args(inv);
    let force = inv.has_flag("force")
        || inv.has_flag("f")
        || inv.args.iter().any(|a| a == "-f" || a == "--force");

    let (src_flag, after_src) = extract_flag_and_args(&after_force, &["--src", "--build"]);
    let (bin_flag, positional) = extract_flag_and_args(&after_src, &["--bin", "--prebuilt"]);
    let want_src = src_flag || inv.has_flag("src") || inv.has_flag("build");
    let want_bin = bin_flag || inv.has_flag("bin") || inv.has_flag("prebuilt");

    let mode = match (want_src, want_bin) {
        (true, true) => {
            return Err(CoreError::Plugin {
                module_id: "core.pkg".into(),
                message: "нельзя одновременно передавать --src и --bin".into(),
            });
        }
        (true, false) => Some(InstallMode::Source),
        (false, true) => Some(InstallMode::Prebuilt),
        (false, false) => None,
    };
    Ok((force, mode, positional))
}

fn is_python_pkg(pkg: &PackageEntry) -> bool {
    pkg.kind.eq_ignore_ascii_case("python")
        || pkg.kind.eq_ignore_ascii_case("hikka")
        || pkg.kind.eq_ignore_ascii_case("py")
        || pkg.file_location().is_some_and(|f| has_extension(f, ".py"))
        || pkg
            .file_name
            .as_deref()
            .is_some_and(|n| has_extension(n, ".py"))
}

fn resolve_package_extension(
    pkg: &PackageEntry,
    suggested_name: Option<&str>,
    bytes: &[u8],
) -> &'static str {
    if is_wasm_magic(bytes) || pkg.kind.eq_ignore_ascii_case("wasm") {
        return ".wasm";
    }
    if is_python_pkg(pkg) || suggested_name.is_some_and(|n| has_extension(n, ".py")) {
        return ".py";
    }
    ".wasm"
}

fn file_name_from_url_or_path(raw: &str) -> Option<&str> {
    if looks_like_http_url(raw) {
        None
    } else {
        Path::new(raw).file_name().and_then(|s| s.to_str())
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Parse `owner/repo[@branch]`, `https://github.com/owner/repo`, or `.../tree/<branch>`.
pub fn parse_github_spec(raw: &str) -> Option<GitHubRepoSpec> {
    let trimmed = raw.trim().trim_end_matches('/');
    if looks_like_http_url(trimmed) {
        let after_host = trimmed
            .strip_prefix("https://github.com/")
            .or_else(|| trimmed.strip_prefix("http://github.com/"))?;
        let parts: Vec<&str> = after_host.split('/').filter(|s| !s.is_empty()).collect();
        if parts.len() < 2 {
            return None;
        }
        let owner = parts[0].to_string();
        let repo = parts[1].trim_end_matches(".git").to_string();
        let branch = if parts.len() >= 4 && (parts[2] == "tree" || parts[2] == "blob") {
            Some(parts[3].to_string())
        } else {
            None
        };
        return Some(GitHubRepoSpec {
            owner,
            repo,
            branch,
        });
    }

    if trimmed.contains('\\') || trimmed.contains(':') || Path::new(trimmed).exists() {
        return None;
    }
    let (slug, branch) = match trimmed.split_once('@') {
        Some((s, b)) if !b.trim().is_empty() => (s, Some(b.trim().to_string())),
        _ => (trimmed, None),
    };
    let mut parts = slug.split('/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim().trim_end_matches(".git");
    if parts.next().is_some()
        || owner.is_empty()
        || repo.is_empty()
        || owner.starts_with('.')
        || !owner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return None;
    }
    Some(GitHubRepoSpec {
        owner: owner.to_string(),
        repo: repo.to_string(),
        branch,
    })
}

async fn fetch_repo_index(
    host: &HostBridge,
    source: &str,
    default_name: Option<&str>,
) -> Result<RepoEntry> {
    if let Some(spec) = parse_github_spec(source) {
        return fetch_github_repo(host, source, &spec, default_name).await;
    }
    if looks_like_http_url(source) {
        return fetch_http_repo(host, source, default_name).await;
    }
    load_local_repo(source, default_name)
}

async fn fetch_github_repo(
    host: &HostBridge,
    original_source: &str,
    spec: &GitHubRepoSpec,
    default_name: Option<&str>,
) -> Result<RepoEntry> {
    let branches: Vec<String> = match &spec.branch {
        Some(b) => vec![b.clone()],
        None => vec!["main".into(), "master".into()],
    };
    let repo_name = default_name
        .map(str::to_string)
        .unwrap_or_else(|| spec.repo.clone());

    for branch in &branches {
        let raw_base = format!(
            "https://raw.githubusercontent.com/{}/{}/{}",
            spec.owner, spec.repo, branch
        );
        for index_file in ["xiks-repo.json", "index.json", "repo.json"] {
            let url = format!("{raw_base}/{index_file}");
            if let Ok((bytes, _)) = fetch_http_bytes(host, &url).await {
                let mut entry = parse_repo_json_bytes(
                    &bytes,
                    &repo_name,
                    original_source,
                    Some(&raw_base),
                    None,
                )?;
                entry.kind = RepoKind::GitHub;
                return Ok(entry);
            }
        }

        let full_txt_url = format!("{raw_base}/full.txt");
        if let Ok((bytes, _)) = fetch_http_bytes(host, &full_txt_url).await
            && let Ok(text) = String::from_utf8(bytes)
        {
            let packages = parse_hikka_full_txt(&text, Some(&raw_base), None);
            if !packages.is_empty() {
                return Ok(RepoEntry {
                    name: repo_name,
                    source: original_source.to_string(),
                    kind: RepoKind::GitHub,
                    description: format!("GitHub ({}/{} @ {branch})", spec.owner, spec.repo),
                    packages,
                });
            }
        }

        let tree_url = format!(
            "https://api.github.com/repos/{}/{}/git/trees/{branch}?recursive=1",
            spec.owner, spec.repo
        );
        if let Ok(resp) = host
            .http_fetch(HttpRequest {
                url: tree_url,
                method: "GET".into(),
                headers: vec![
                    ("User-Agent".into(), "xiks-pkg/0.1".into()),
                    ("Accept".into(), "application/vnd.github+json".into()),
                ],
                body: None,
                timeout_ms: Some(20_000),
            })
            .await
            && (200..300).contains(&resp.status)
            && let Ok(packages) =
                parse_github_tree_json(&spec.owner, &spec.repo, branch, &resp.body)
            && !packages.is_empty()
        {
            return Ok(RepoEntry {
                name: repo_name,
                source: original_source.to_string(),
                kind: RepoKind::GitHub,
                description: format!("GitHub ({}/{} @ {branch})", spec.owner, spec.repo),
                packages,
            });
        }
    }

    Err(CoreError::Http(format!(
        "не удалось получить индекс GitHub репозитория '{}/{}' (проверены xiks-repo.json, full.txt и GitHub API)",
        spec.owner, spec.repo
    )))
}

#[derive(Deserialize)]
struct GitHubTreeResponse {
    tree: Vec<GitHubTreeNode>,
}

#[derive(Deserialize)]
struct GitHubTreeNode {
    path: String,
    #[serde(rename = "type")]
    node_type: String,
}

/// Parse GitHub `/git/trees/{branch}?recursive=1` JSON into `.wasm` / `.py` `PackageEntry` list.
pub fn parse_github_tree_json(
    owner: &str,
    repo: &str,
    branch: &str,
    body: &[u8],
) -> Result<Vec<PackageEntry>> {
    let parsed: GitHubTreeResponse = serde_json::from_slice(body)?;
    let raw_base = format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}");
    let mut packages = Vec::new();

    for node in parsed.tree {
        if node.node_type != "blob" {
            continue;
        }
        let path_lower = node.path.to_ascii_lowercase();
        if path_lower.starts_with('.')
            || path_lower.contains("/.")
            || path_lower.starts_with("tests/")
            || path_lower == "setup.py"
            || path_lower.ends_with("/__init__.py")
            || path_lower == "__init__.py"
        {
            continue;
        }
        let kind = if path_lower.ends_with(".wasm") {
            "wasm"
        } else if path_lower.ends_with(".py") {
            "python"
        } else {
            continue;
        };
        let fname = node.path.rsplit('/').next().unwrap_or(&node.path);
        let stem = fname.rsplit_once('.').map(|(s, _)| s).unwrap_or(fname);
        let id = sanitize_file_name(stem, None, "mod").to_ascii_lowercase();
        packages.push(PackageEntry {
            id,
            name: stem.to_string(),
            version: branch.to_string(),
            description: format!("{owner}/{repo}: {}", node.path),
            author: owner.to_string(),
            kind: kind.to_string(),
            file: Some(format!("{raw_base}/{}", node.path.trim_start_matches('/'))),
            src: None,
            rev: None,
            subdir: None,
            package: None,
            sha256: None,
            tags: Vec::new(),
            requires: Vec::new(),
            file_name: Some(fname.to_string()),
        });
    }
    Ok(packages)
}

async fn fetch_http_repo(
    host: &HostBridge,
    url: &str,
    default_name: Option<&str>,
) -> Result<RepoEntry> {
    let (bytes, suggested) = fetch_http_bytes(host, url).await?;
    let base_url = url.rsplit_once('/').map(|(dir, _)| dir).unwrap_or(url);
    let fallback_name = default_name
        .map(str::to_string)
        .or_else(|| {
            suggested
                .as_deref()
                .map(|n| sanitize_file_name(n, None, "repo"))
        })
        .or_else(|| file_name_from_url(url).map(|n| sanitize_file_name(&n, None, "repo")))
        .unwrap_or_else(|| "http_repo".into());

    if let Ok(entry) = parse_repo_json_bytes(&bytes, &fallback_name, url, Some(base_url), None) {
        return Ok(entry);
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        CoreError::Http(format!(
            "репозиторий '{url}' вернул некорректный JSON / текст"
        ))
    })?;
    let packages = parse_hikka_full_txt(&text, Some(base_url), None);
    if packages.is_empty() {
        return Err(CoreError::Http(format!(
            "по ссылке '{url}' не найдены пакеты (ожидается JSON индекс или Hikka full.txt)"
        )));
    }
    Ok(RepoEntry {
        name: fallback_name,
        source: url.to_string(),
        kind: RepoKind::HikkaFullTxt,
        description: format!("Hikka repo ({url})"),
        packages,
    })
}

fn load_local_repo(path_str: &str, default_name: Option<&str>) -> Result<RepoEntry> {
    let path = Path::new(path_str);
    if !path.exists() {
        return Err(CoreError::Plugin {
            module_id: "core.pkg".into(),
            message: format!("локальный репозиторий '{path_str}' не найден"),
        });
    }
    let fallback_name = default_name
        .map(str::to_string)
        .or_else(|| {
            path.file_stem()
                .or_else(|| path.file_name())
                .and_then(|s| s.to_str())
                .map(|s| sanitize_file_name(s, None, "local_repo"))
        })
        .unwrap_or_else(|| "local_repo".into());

    if path.is_file() {
        let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let bytes = std::fs::read(path)?;
        if has_extension(path_str, ".json")
            || bytes.first().is_some_and(|b| *b == b'{' || *b == b'[')
        {
            let mut entry =
                parse_repo_json_bytes(&bytes, &fallback_name, path_str, None, Some(base_dir))?;
            entry.kind = RepoKind::LocalDir;
            return Ok(entry);
        }
        let text = String::from_utf8(bytes).map_err(|_| CoreError::Plugin {
            module_id: "core.pkg".into(),
            message: format!("файл индекса '{path_str}' не является UTF-8 JSON или full.txt"),
        })?;
        let packages = parse_hikka_full_txt(&text, None, Some(base_dir));
        return Ok(RepoEntry {
            name: fallback_name,
            source: path_str.to_string(),
            kind: RepoKind::LocalDir,
            description: format!("Local full.txt ({path_str})"),
            packages,
        });
    }

    for manifest_name in ["xiks-repo.json", "index.json", "repo.json"] {
        let candidate = path.join(manifest_name);
        if candidate.is_file() {
            let bytes = std::fs::read(&candidate)?;
            let mut entry =
                parse_repo_json_bytes(&bytes, &fallback_name, path_str, None, Some(path))?;
            entry.kind = RepoKind::LocalDir;
            return Ok(entry);
        }
    }

    let full_txt = path.join("full.txt");
    if full_txt.is_file() {
        let text = std::fs::read_to_string(&full_txt)?;
        let packages = parse_hikka_full_txt(&text, None, Some(path));
        return Ok(RepoEntry {
            name: fallback_name,
            source: path_str.to_string(),
            kind: RepoKind::LocalDir,
            description: format!("Local full.txt ({})", path.display()),
            packages,
        });
    }

    let mut packages = Vec::new();
    collect_local_dir_packages(path, path, &mut packages)?;
    Ok(RepoEntry {
        name: fallback_name,
        source: path_str.to_string(),
        kind: RepoKind::LocalDir,
        description: format!("Локальный каталог ({})", path.display()),
        packages,
    })
}

fn collect_local_dir_packages(root: &Path, dir: &Path, out: &mut Vec<PackageEntry>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        if p.is_file() && (has_extension(&name_str, ".wasm") || has_extension(&name_str, ".py")) {
            let kind = if has_extension(&name_str, ".wasm") {
                "wasm"
            } else {
                "python"
            };
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("module");
            let bytes = std::fs::read(&p)?;
            let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy();
            out.push(PackageEntry {
                id: sanitize_file_name(stem, None, "mod").to_ascii_lowercase(),
                name: stem.to_string(),
                version: "local".into(),
                description: rel.to_string(),
                author: String::new(),
                kind: kind.into(),
                file: Some(p.to_string_lossy().to_string()),
                src: None,
                rev: None,
                subdir: None,
                package: None,
                sha256: Some(sha256_hex(&bytes)),
                tags: Vec::new(),
                requires: Vec::new(),
                file_name: Some(name_str.to_string()),
            });
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct RawRepoObject {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default, alias = "modules")]
    packages: Vec<PackageEntry>,
}

/// Parse structured repo JSON object or flat array, validating `file`/`src` and resolving relative targets.
pub fn parse_repo_json_bytes(
    bytes: &[u8],
    fallback_name: &str,
    source: &str,
    base_url: Option<&str>,
    base_dir: Option<&Path>,
) -> Result<RepoEntry> {
    let (name, description, mut packages) =
        if let Ok(obj) = serde_json::from_slice::<RawRepoObject>(bytes) {
            (
                if obj.name.trim().is_empty() {
                    fallback_name.to_string()
                } else {
                    obj.name
                },
                obj.description,
                obj.packages,
            )
        } else {
            let list: Vec<PackageEntry> = serde_json::from_slice(bytes)?;
            (fallback_name.to_string(), String::new(), list)
        };

    for pkg in &mut packages {
        pkg.file = pkg
            .file
            .take()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        pkg.src = pkg
            .src
            .take()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if pkg.file.is_none() && pkg.src.is_none() {
            return Err(CoreError::Plugin {
                module_id: "core.pkg".into(),
                message: format!(
                    "некорректный манифест репозитория: у пакета '{}' должно быть указано поле 'file' или 'src'",
                    pkg.id
                ),
            });
        }

        if let Some(f) = pkg.file.take() {
            pkg.file = Some(resolve_rel_target(&f, base_url, base_dir));
        }
        if let Some(s) = pkg.src.take() {
            let (resolved_src, inferred_rev, inferred_subdir) =
                resolve_src_target(&s, base_url, base_dir);
            pkg.src = Some(resolved_src);
            if pkg.rev.is_none() {
                pkg.rev = inferred_rev;
            }
            if pkg.subdir.is_none() {
                pkg.subdir = inferred_subdir;
            }
        }
    }

    Ok(RepoEntry {
        name,
        source: source.to_string(),
        kind: RepoKind::JsonIndex,
        description,
        packages,
    })
}

/// Parse a Hikka-style `full.txt` module list (`mod.py` lines).
pub fn parse_hikka_full_txt(
    text: &str,
    base_url: Option<&str>,
    base_dir: Option<&Path>,
) -> Vec<PackageEntry> {
    let mut packages = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let target = resolve_rel_target(trimmed, base_url, base_dir);
        let fname = trimmed
            .split('?')
            .next()
            .unwrap_or(trimmed)
            .rsplit('/')
            .next()
            .unwrap_or(trimmed);
        let stem = fname.rsplit_once('.').map(|(s, _)| s).unwrap_or(fname);
        let kind = if has_extension(fname, ".wasm") {
            "wasm"
        } else {
            "python"
        };
        packages.push(PackageEntry {
            id: sanitize_file_name(stem, None, "mod").to_ascii_lowercase(),
            name: stem.to_string(),
            version: "latest".into(),
            description: format!("Hikka full.txt • {fname}"),
            author: String::new(),
            kind: kind.into(),
            file: Some(target),
            src: None,
            rev: None,
            subdir: None,
            package: None,
            sha256: None,
            tags: Vec::new(),
            requires: Vec::new(),
            file_name: Some(sanitize_file_name(
                fname,
                Some(if kind == "wasm" { ".wasm" } else { ".py" }),
                "mod",
            )),
        });
    }
    packages
}

fn resolve_src_target(
    raw: &str,
    base_url: Option<&str>,
    base_dir: Option<&Path>,
) -> (String, Option<String>, Option<String>) {
    let trimmed = raw.trim();
    if looks_like_http_url(trimmed)
        || looks_like_git_url(trimmed)
        || looks_like_git_repo_page(trimmed)
        || Path::new(trimmed).is_absolute()
    {
        return (trimmed.to_string(), None, None);
    }

    if let Some(dir) = base_dir {
        let joined = if trimmed == "." {
            dir.to_path_buf()
        } else {
            dir.join(trimmed)
        };
        return (joined.to_string_lossy().to_string(), None, None);
    }

    if let Some(base) = base_url {
        // Resolve repo-relative `src` on GitHub (`raw.githubusercontent.com/{owner}/{repo}/{branch}[/sub]`) to `.git` + `rev` + `subdir`.
        if let Some(after) = base.strip_prefix("https://raw.githubusercontent.com/") {
            let parts: Vec<&str> = after.split('/').filter(|s| !s.is_empty()).collect();
            if parts.len() >= 3 {
                let owner = parts[0];
                let repo = parts[1];
                let branch = parts[2];
                let base_sub = if parts.len() > 3 {
                    Some(parts[3..].join("/"))
                } else {
                    None
                };
                let rel_clean = trimmed.trim_start_matches("./").trim_matches('/');
                let combined_sub = match (base_sub, rel_clean) {
                    (Some(b), "" | ".") => Some(b),
                    (Some(b), r) => Some(format!("{b}/{r}")),
                    (None, "" | ".") => None,
                    (None, r) => Some(r.to_string()),
                };
                return (
                    format!("https://github.com/{owner}/{repo}.git"),
                    Some(branch.to_string()),
                    combined_sub,
                );
            }
        }
        return (resolve_rel_target(trimmed, Some(base), None), None, None);
    }

    (trimmed.to_string(), None, None)
}

fn resolve_rel_target(raw: &str, base_url: Option<&str>, base_dir: Option<&Path>) -> String {
    let trimmed = raw.trim();
    if looks_like_http_url(trimmed) || Path::new(trimmed).is_absolute() {
        return trimmed.to_string();
    }
    if let Some(base) = base_url {
        return format!(
            "{}/{}",
            base.trim_end_matches('/'),
            trimmed.trim_start_matches("./").trim_start_matches('/')
        );
    }
    if let Some(dir) = base_dir {
        let joined: PathBuf = if trimmed == "." {
            dir.to_path_buf()
        } else {
            dir.join(trimmed)
        };
        return joined.to_string_lossy().to_string();
    }
    trimmed.to_string()
}
