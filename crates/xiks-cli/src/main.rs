mod onboarding;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use onboarding::{
    InteractiveAuthPrompt, init_terminal_theme, print_banner, print_outro, print_section,
    print_step_info, print_step_ok, run_onboarding_wizard,
};
use owo_colors::OwoColorize;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing_subscriber::EnvFilter;
use xiks_core::{Storage, XiksCore};
use xiks_modules::register_builtin_modules;
use xiks_tg::{AuthPrompt, ConnectedTelegram, TelegramConfig};
use xiks_types::{CoreInfo, ThemeSpec, UiAccessPolicy};
use xiks_wasm::{WasmPluginLoader, WasmRuntime};

#[derive(Debug, Parser)]
#[command(name = "xiks", version, about = "Xiks — modular Rust Telegram userbot")]
struct Cli {
    #[arg(long, default_value = "xiks.toml")]
    config: PathBuf,

    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Start the Xiks userbot (interactive onboarding on first run).
    Run,
    /// List built-in UI themes.
    Themes,
    /// Run interactive setup wizard to create or overwrite xiks.toml.
    InitConfig {
        /// Overwrite existing config without asking.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AppConfig {
    pub api_id: i32,
    pub api_hash: String,
    #[serde(default)]
    pub bot_token: Option<String>,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default = "default_plugins_dir")]
    pub plugins_dir: PathBuf,
    #[serde(default = "default_prefixes")]
    pub prefixes: Vec<String>,
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default)]
    pub ui_access: Option<String>,
    #[serde(default)]
    pub command_access: Option<String>,
    #[serde(default)]
    pub auto_clean_ui: Option<bool>,
    #[serde(default)]
    pub catch_up: bool,
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("data")
}

fn default_plugins_dir() -> PathBuf {
    PathBuf::from("plugins")
}

fn default_prefixes() -> Vec<String> {
    vec![".".into()]
}

fn default_language() -> String {
    "ru".into()
}

fn default_theme() -> String {
    "aurora".into()
}

fn load_or_create_config(path: &Path, force_recreate: bool) -> Result<AppConfig> {
    if path.exists() && !force_recreate {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        return toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()));
    }

    let wizard = run_onboarding_wizard()?;
    let cfg = AppConfig {
        api_id: wizard.api_id,
        api_hash: wizard.api_hash,
        bot_token: wizard.bot_token,
        data_dir: default_data_dir(),
        plugins_dir: default_plugins_dir(),
        prefixes: wizard.prefixes,
        language: wizard.language,
        theme: wizard.theme,
        ui_access: None,
        command_access: None,
        auto_clean_ui: None,
        catch_up: false,
    };
    let serialized = toml::to_string_pretty(&cfg)?;
    std::fs::write(path, serialized)?;
    print_step_ok(&format!("Конфигурация сохранена в {}", path.display()));
    print_outro("Переходим к подключению Telegram...");
    Ok(cfg)
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let cli = Cli::parse();
    match cli.command.unwrap_or(CliCommand::Run) {
        CliCommand::Themes => {
            init_terminal_theme();
            print_banner("Встроенные темы оформления");
            for theme in ThemeSpec::presets() {
                println!(
                    "│ {} {} ({}) — {}",
                    theme.icons.star.fallback,
                    theme.name.bright_white().bold(),
                    theme.id.bright_cyan(),
                    theme.description.dimmed()
                );
            }
            println!(
                "{}",
                "└──────────────────────────────────────────────────────".bright_cyan()
            );
        }
        CliCommand::InitConfig { force } => {
            if cli.config.exists() && !force {
                init_terminal_theme();
                let overwrite = inquire::Confirm::new(&format!(
                    "Файл {} уже существует. Перезаписать?",
                    cli.config.display()
                ))
                .with_default(false)
                .prompt()?;
                if !overwrite {
                    return Ok(());
                }
            }
            let _ = load_or_create_config(&cli.config, true)?;
        }
        CliCommand::Run => {
            let cfg = load_or_create_config(&cli.config, false)?;
            run_userbot(cfg, &cli.config).await?;
        }
    }
    Ok(())
}

async fn run_userbot(cfg: AppConfig, config_path: &Path) -> Result<()> {
    init_terminal_theme();
    std::fs::create_dir_all(&cfg.data_dir)?;
    std::fs::create_dir_all(&cfg.plugins_dir)?;

    print_banner("Запуск Telegram-рантайма");
    print_section("Авторизация и подключение");

    let tg_cfg = TelegramConfig {
        api_id: cfg.api_id,
        api_hash: cfg.api_hash.clone(),
        user_session_path: cfg.data_dir.join("user.session"),
        bot_session_path: Some(cfg.data_dir.join("bot.session")),
        bot_token: cfg.bot_token.clone(),
        catch_up: cfg.catch_up,
    };

    let prompt = InteractiveAuthPrompt::new();
    prompt.on_status("Подключение к серверам Telegram...").await;
    let connected = ConnectedTelegram::connect(&tg_cfg, &prompt).await?;
    prompt.finish();

    print_step_ok(&format!("Аккаунт подключён (ID: {})", connected.owner_id));
    match &connected.bot_username {
        Some(bot) => print_step_ok(&format!("Inline-бот активен: @{bot}")),
        None => print_step_info("Inline-бот не подключён (включён fallback-рендер)"),
    }

    let storage = Storage::open(cfg.data_dir.join("xiks.db"))?;
    let ui_access_override = cfg.ui_access.as_deref().and_then(UiAccessPolicy::parse);
    let cmd_access_override = cfg
        .command_access
        .as_deref()
        .and_then(xiks_types::CommandAccessPolicy::parse);

    let initial_core = CoreInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        prefixes: cfg.prefixes,
        language: cfg.language,
        theme_id: cfg.theme,
        inline_bot_username: connected.bot_username.clone(),
        owner_id: connected.owner_id,
        ui_access: ui_access_override.unwrap_or_default(),
        command_access: cmd_access_override.unwrap_or_default(),
        auto_clean_ui: cfg.auto_clean_ui.unwrap_or(true),
        plugins_dir: cfg.plugins_dir.to_string_lossy().to_string(),
        data_dir: cfg.data_dir.to_string_lossy().to_string(),
        config_path: config_path.to_string_lossy().to_string(),
    };

    let core = XiksCore::boot(storage.clone(), initial_core, connected.gateway.clone())?;
    if ui_access_override.is_some() || cmd_access_override.is_some() || cfg.auto_clean_ui.is_some()
    {
        core.config.update_core_info(|c| {
            if let Some(u) = ui_access_override {
                c.ui_access = u;
            }
            if let Some(cmd) = cmd_access_override {
                c.command_access = cmd;
            }
            if let Some(auto_clean) = cfg.auto_clean_ui {
                c.auto_clean_ui = auto_clean;
            }
        })?;
    }
    let wasm_runtime = Arc::new(WasmRuntime::new()?);
    core.registry
        .register_loader(Arc::new(WasmPluginLoader::new(wasm_runtime)));

    register_builtin_modules(&core.registry).await?;
    xiks_compat::register_python_compat(&core.registry, &cfg.data_dir).await?;

    for rec in storage.list_module_records()? {
        if let Err(err) = core
            .registry
            .load_location(&rec.location, Some(rec.granted_caps))
            .await
        {
            tracing::warn!(module = %rec.module_id, path = %rec.location, error = %err, "failed to restore module");
        } else if !rec.enabled {
            let _ = core.registry.set_enabled(&rec.module_id, false);
        }
    }

    if let Ok(entries) = std::fs::read_dir(&cfg.plugins_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("wasm") || ext.eq_ignore_ascii_case("py")
                })
            {
                let loc = path.to_string_lossy().to_string();
                if let Err(err) = core.registry.load_location(&loc, None).await {
                    tracing::debug!(path = %loc, error = %err, "skipping plugin auto-load");
                }
            }
        }
    }

    let info = core.config.core_info();
    print_step_ok(&format!(
        "Загружено модулей: {} • Префиксы: {} • Тема: {}",
        core.registry.list_modules().len(),
        info.prefixes.join(" "),
        info.theme_id
    ));
    print_outro("Xiks запущен! Нажмите Ctrl+C для остановки.");

    connected.run_until_shutdown(core.dispatcher).await?;
    Ok(())
}
