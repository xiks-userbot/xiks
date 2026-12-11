use indicatif::{ProgressBar, ProgressStyle};
use inquire::ui::{Attributes, Color, ErrorMessageRenderConfig, RenderConfig, StyleSheet, Styled};
use inquire::validator::Validation;
use inquire::{Confirm, InquireError, Password, PasswordDisplayMode, Select, Text};
use owo_colors::OwoColorize;
use std::sync::Mutex;
use std::time::Duration;
use xiks_core::CoreError;
use xiks_tg::AuthPrompt;
use xiks_types::ThemeSpec;

pub fn init_terminal_theme() {
    inquire::set_global_render_config(xiks_render_config());
}

pub fn xiks_render_config() -> RenderConfig<'static> {
    let mut cfg = RenderConfig::default_colored()
        .with_prompt_prefix(Styled::new("◆").with_fg(Color::LightCyan))
        .with_answered_prompt_prefix(Styled::new("✓").with_fg(Color::LightGreen))
        .with_highlighted_option_prefix(Styled::new("▸").with_fg(Color::LightMagenta))
        .with_canceled_prompt_indicator(Styled::new("отменено").with_fg(Color::LightRed))
        .with_help_message(StyleSheet::new().with_fg(Color::DarkGrey))
        .with_answer(
            StyleSheet::new()
                .with_fg(Color::LightCyan)
                .with_attr(Attributes::BOLD),
        )
        .with_error_message(
            ErrorMessageRenderConfig::default_colored()
                .with_prefix(Styled::new("✕").with_fg(Color::LightRed))
                .with_message(StyleSheet::new().with_fg(Color::LightRed)),
        );
    cfg.placeholder = StyleSheet::new().with_fg(Color::DarkGrey);
    cfg.password_mask = '•';
    cfg.new_line_prefix = Some(Styled::new("│ ").with_fg(Color::DarkGrey));
    cfg
}

fn render_config_with_rail() -> RenderConfig<'static> {
    let mut cfg = xiks_render_config();
    cfg.prompt = StyleSheet::new().with_attr(Attributes::BOLD);
    cfg
}

pub fn print_banner(subtitle: &str) {
    println!();
    println!(
        "{}",
        "╭──────────────────────────────────────────────────────╮".bright_cyan()
    );
    println!(
        "{}  {} {}  {}  {}",
        "│".bright_cyan(),
        "⚡".bright_yellow(),
        format!("Xiks v{}", env!("CARGO_PKG_VERSION"))
            .bright_white()
            .bold(),
        "•".dimmed(),
        subtitle.bright_magenta()
    );
    println!(
        "{}",
        "╰──────────────────────────────────────────────────────╯".bright_cyan()
    );
    println!("{}", "│".dimmed());
}

pub fn print_section(title: &str) {
    println!("{}  {}", "┌".bright_cyan(), title.bright_white().bold());
    println!("{}", "│".dimmed());
}

pub fn print_step_info(msg: &str) {
    println!("{} {} {}", "│".dimmed(), "•".bright_cyan(), msg);
}

pub fn print_step_warn(msg: &str) {
    println!(
        "{} {} {}",
        "│".dimmed(),
        "⚠".bright_yellow(),
        msg.bright_yellow()
    );
}

pub fn print_step_ok(msg: &str) {
    println!(
        "{} {} {}",
        "│".dimmed(),
        "✓".bright_green().bold(),
        msg.bright_green()
    );
}

pub fn print_outro(msg: &str) {
    println!("{}  {}", "└".bright_cyan(), msg.bright_green().bold());
    println!();
}

pub fn start_spinner(message: &str) -> ProgressBar {
    let pb = ProgressBar::new_spinner();
    let style = ProgressStyle::with_template("{prefix:.dim} {spinner:.cyan} {msg}")
        .unwrap_or_else(|_| ProgressStyle::default_spinner())
        .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", "✓"]);
    pb.set_style(style);
    pb.set_prefix("│");
    pb.set_message(message.to_string());
    pb.enable_steady_tick(Duration::from_millis(80));
    pb
}

pub struct WizardResult {
    pub api_id: i32,
    pub api_hash: String,
    pub bot_token: Option<String>,
    pub prefixes: Vec<String>,
    pub theme: String,
    pub language: String,
}

pub fn run_onboarding_wizard() -> anyhow::Result<WizardResult> {
    init_terminal_theme();
    print_banner("Мастер первичной настройки");
    print_section("Учётные данные Telegram API");
    print_step_info("Ключи можно получить на https://my.telegram.org/apps");
    println!("{}", "│".dimmed());

    let cfg = render_config_with_rail();

    let api_id_raw = Text::new("Telegram API ID")
        .with_render_config(cfg)
        .with_placeholder("12345678")
        .with_help_message("Целое положительное число из my.telegram.org")
        .with_validator(|s: &str| match validate_api_id(s) {
            Ok(_) => Ok(Validation::Valid),
            Err(msg) => Ok(Validation::Invalid(msg.into())),
        })
        .prompt()
        .map_err(map_inquire_err)?;
    let api_id: i32 = api_id_raw.trim().parse()?;

    let api_hash = Password::new("Telegram API Hash")
        .with_render_config(cfg)
        .with_display_mode(PasswordDisplayMode::Masked)
        .with_display_toggle_enabled()
        .without_confirmation()
        .with_help_message("32 hex-символа • Ctrl+R показать/скрыть")
        .with_validator(|s: &str| match validate_api_hash(s) {
            Ok(()) => Ok(Validation::Valid),
            Err(msg) => Ok(Validation::Invalid(msg.into())),
        })
        .prompt()
        .map_err(map_inquire_err)?;

    let use_bot = Confirm::new("Подключить Companion Inline-бота для кнопок и красивого UI?")
        .with_render_config(cfg)
        .with_default(true)
        .with_help_message(
            "Рекомендуется: позволяет рендерить интерактивные .help и .cfg (токен от @BotFather)",
        )
        .prompt()
        .map_err(map_inquire_err)?;

    let bot_token = if use_bot {
        let tok = Password::new("Токен бота (@BotFather)")
            .with_render_config(cfg)
            .with_display_mode(PasswordDisplayMode::Masked)
            .with_display_toggle_enabled()
            .without_confirmation()
            .with_help_message("Формат: 123456789:AAH... • Ctrl+R показать/скрыть")
            .with_validator(|s: &str| match validate_bot_token(s) {
                Ok(()) => Ok(Validation::Valid),
                Err(msg) => Ok(Validation::Invalid(msg.into())),
            })
            .prompt()
            .map_err(map_inquire_err)?;
        Some(tok.trim().to_string())
    } else {
        None
    };

    println!("{}", "│".dimmed());
    print_section("Персонализация");

    let prefix_choices = vec![
        ".  (точка — классика)",
        "!  (восклицательный знак)",
        ",  (запятая)",
        "Свой префикс...",
    ];
    let prefix_choice = Select::new("Префикс команд", prefix_choices)
        .with_render_config(cfg)
        .with_help_message("Потом можно поменять в любой момент через .prefix или .cfg")
        .prompt()
        .map_err(map_inquire_err)?;

    let prefixes = if prefix_choice.starts_with("Свой") {
        let custom = Text::new("Введите префикс(ы) через пробел")
            .with_render_config(cfg)
            .with_placeholder("! ?")
            .with_validator(|s: &str| {
                let parts: Vec<_> = s.split_whitespace().collect();
                if parts.is_empty() {
                    Ok(Validation::Invalid("Введите хотя бы один префикс".into()))
                } else {
                    Ok(Validation::Valid)
                }
            })
            .prompt()
            .map_err(map_inquire_err)?;
        custom.split_whitespace().map(str::to_string).collect()
    } else {
        let first = prefix_choice
            .split_whitespace()
            .next()
            .unwrap_or(".")
            .to_string();
        vec![first]
    };

    let presets = ThemeSpec::presets();
    let theme_labels: Vec<String> = presets
        .iter()
        .map(|t| format!("{} ({}) — {}", t.name, t.id, t.description))
        .collect();
    let selected_theme_label = Select::new("Тема оформления UI", theme_labels.clone())
        .with_render_config(cfg)
        .prompt()
        .map_err(map_inquire_err)?;
    let theme_idx = theme_labels
        .iter()
        .position(|l| l == &selected_theme_label)
        .unwrap_or(0);
    let theme = presets[theme_idx].id.clone();

    let lang_choice = Select::new("Язык интерфейса", vec!["Русский (ru)", "English (en)"])
        .with_render_config(cfg)
        .prompt()
        .map_err(map_inquire_err)?;
    let language = if lang_choice.contains("(en)") {
        "en".into()
    } else {
        "ru".into()
    };

    Ok(WizardResult {
        api_id,
        api_hash: api_hash.trim().to_string(),
        bot_token,
        prefixes,
        theme,
        language,
    })
}

pub struct InteractiveAuthPrompt {
    spinner: Mutex<Option<ProgressBar>>,
}

impl Default for InteractiveAuthPrompt {
    fn default() -> Self {
        Self::new()
    }
}

impl InteractiveAuthPrompt {
    pub fn new() -> Self {
        Self {
            spinner: Mutex::new(None),
        }
    }

    pub fn finish(&self) {
        self.stop_spinner();
    }

    fn stop_spinner(&self) {
        if let Some(pb) = self.spinner.lock().expect("spinner lock").take() {
            pb.finish_and_clear();
        }
    }
}

#[async_trait::async_trait]
impl AuthPrompt for InteractiveAuthPrompt {
    async fn prompt_phone(&self) -> xiks_core::Result<String> {
        self.stop_spinner();
        tokio::task::spawn_blocking(|| {
            let cfg = render_config_with_rail();
            Text::new("Номер телефона Telegram")
                .with_render_config(cfg)
                .with_placeholder("+79991234567")
                .with_help_message("В международном формате с префиксом '+'")
                .with_validator(|s: &str| match validate_phone(s) {
                    Ok(()) => Ok(Validation::Valid),
                    Err(msg) => Ok(Validation::Invalid(msg.into())),
                })
                .prompt()
                .map(|s| s.trim().to_string())
                .map_err(|e| CoreError::Telegram(format!("ввод телефона отменён: {e}")))
        })
        .await
        .map_err(|e| CoreError::Telegram(e.to_string()))?
    }

    async fn prompt_code(&self) -> xiks_core::Result<String> {
        self.stop_spinner();
        tokio::task::spawn_blocking(|| {
            let cfg = render_config_with_rail();
            Text::new("Код подтверждения")
                .with_render_config(cfg)
                .with_placeholder("12345")
                .with_help_message("Придёт в приложение Telegram или по SMS")
                .with_validator(|s: &str| match validate_login_code(s) {
                    Ok(()) => Ok(Validation::Valid),
                    Err(msg) => Ok(Validation::Invalid(msg.into())),
                })
                .prompt()
                .map(|s| s.chars().filter(|c| c.is_ascii_digit()).collect())
                .map_err(|e| CoreError::Telegram(format!("ввод кода отменён: {e}")))
        })
        .await
        .map_err(|e| CoreError::Telegram(e.to_string()))?
    }

    async fn prompt_password(&self, hint: Option<&str>) -> xiks_core::Result<String> {
        self.stop_spinner();
        let hint_owned = hint.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            let cfg = render_config_with_rail();
            let help = match &hint_owned {
                Some(h) if !h.trim().is_empty() => {
                    format!("Подсказка: {h} • Ctrl+R показать/скрыть")
                }
                _ => "Ctrl+R показать/скрыть вводимые символы".to_string(),
            };
            Password::new("Облачный пароль (2FA)")
                .with_render_config(cfg)
                .with_display_mode(PasswordDisplayMode::Masked)
                .with_display_toggle_enabled()
                .without_confirmation()
                .with_help_message(&help)
                .with_validator(|s: &str| {
                    if s.is_empty() {
                        Ok(Validation::Invalid("Пароль не может быть пустым".into()))
                    } else {
                        Ok(Validation::Valid)
                    }
                })
                .prompt()
                .map_err(|e| CoreError::Telegram(format!("ввод 2FA пароля отменён: {e}")))
        })
        .await
        .map_err(|e| CoreError::Telegram(e.to_string()))?
    }

    async fn on_status(&self, message: &str) {
        self.stop_spinner();
        let pb = start_spinner(message);
        *self.spinner.lock().expect("spinner lock") = Some(pb);
    }

    async fn on_warn(&self, message: &str) {
        self.stop_spinner();
        print_step_warn(message);
    }

    async fn on_success(&self, message: &str) {
        self.stop_spinner();
        print_step_ok(message);
    }
}

fn map_inquire_err(err: InquireError) -> anyhow::Error {
    anyhow::anyhow!("Настройка прервана: {err}")
}

pub fn validate_api_id(raw: &str) -> Result<i32, &'static str> {
    let trimmed = raw.trim();
    let parsed = trimmed
        .parse::<i32>()
        .map_err(|_| "API ID должен быть целым числом (например 12345678)")?;
    if parsed <= 0 {
        return Err("API ID должен быть положительным числом");
    }
    Ok(parsed)
}

pub fn validate_api_hash(raw: &str) -> Result<(), &'static str> {
    let trimmed = raw.trim();
    if trimmed.len() != 32 || !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("API Hash должен состоять из 32 hex-символов");
    }
    Ok(())
}

pub fn validate_bot_token(raw: &str) -> Result<(), &'static str> {
    let trimmed = raw.trim();
    let Some((id, secret)) = trimmed.split_once(':') else {
        return Err("Токен должен иметь вид <bot_id>:<secret> от @BotFather");
    };
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) || secret.len() < 20 {
        return Err("Некорректный формат токена @BotFather");
    }
    Ok(())
}

pub fn validate_phone(raw: &str) -> Result<(), &'static str> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('+') {
        return Err("Номер должен начинаться с '+' (например +79991234567)");
    }
    let digits = trimmed.chars().filter(|c| c.is_ascii_digit()).count();
    if digits < 7 || digits > 15 {
        return Err("Номер должен содержать от 7 до 15 цифр");
    }
    Ok(())
}

pub fn validate_login_code(raw: &str) -> Result<(), &'static str> {
    let digits = raw.chars().filter(|c| c.is_ascii_digit()).count();
    if digits < 4 || digits > 8 {
        return Err("Введите цифровой код подтверждения (обычно 5 цифр)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validators_accept_valid_credentials_and_reject_typos() {
        assert_eq!(validate_api_id("2040"), Ok(2040));
        assert!(validate_api_id("-5").is_err());
        assert!(validate_api_id("abc").is_err());

        assert!(validate_api_hash("0123456789abcdef0123456789abcdef").is_ok());
        assert!(validate_api_hash("short").is_err());
        assert!(validate_api_hash("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_err());

        assert!(validate_bot_token("123456789:AAH_abcdefghijklmnopqrstuvwxyz").is_ok());
        assert!(validate_bot_token("badtoken").is_err());

        assert!(validate_phone("+7 999 123-45-67").is_ok());
        assert!(validate_phone("89991234567").is_err());

        assert!(validate_login_code("12345").is_ok());
        assert!(validate_login_code("12").is_err());
    }
}
