use crate::protocol::CompatDialect;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use xiks_types::{
    BuiltinAction, Capability, CapabilitySet, CommandSpec, ConfigField, ConfigSchema, ConfigValue,
    FormView, LocalizedText, LoopSpec, ModuleManifest, ModuleSourceKind, SecurityLevel,
    SecurityRule, UiButton, UiView, Validator, WatcherFilter, WatcherSpec, parse_telegram_html,
};

/// Declarative Hikka/FTG validator specification extracted by the Python AST/loader shim.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HikkaValidatorDto {
    String {
        #[serde(default)]
        length: Option<usize>,
    },
    Integer {
        #[serde(default)]
        minimum: Option<i64>,
        #[serde(default)]
        maximum: Option<i64>,
    },
    Float {
        #[serde(default)]
        minimum: Option<f64>,
        #[serde(default)]
        maximum: Option<f64>,
    },
    Boolean,
    Choice {
        options: Vec<String>,
    },
    Series {
        #[serde(default)]
        min_len: Option<usize>,
        #[serde(default)]
        max_len: Option<usize>,
        #[serde(default)]
        inner: Option<Box<HikkaValidatorDto>>,
    },
    Hidden {
        #[serde(default)]
        inner: Option<Box<HikkaValidatorDto>>,
    },
    RegExp {
        regex: String,
    },
    Link,
    TelegramId,
    Union {
        validators: Vec<HikkaValidatorDto>,
    },
    Any,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HikkaConfigDto {
    pub option: String,
    pub default: ConfigValue,
    #[serde(default)]
    pub doc: String,
    #[serde(default)]
    pub doc_ru: Option<String>,
    #[serde(default)]
    pub validator: Option<HikkaValidatorDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HikkaCommandDto {
    pub name: String,
    #[serde(default)]
    pub doc: String,
    #[serde(default)]
    pub ru_doc: Option<String>,
    #[serde(default)]
    pub usage: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub owner_only: bool,
    #[serde(default)]
    pub sudo: bool,
    #[serde(default)]
    pub security: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HikkaWatcherDto {
    pub id: String,
    #[serde(default = "default_true")]
    pub incoming: bool,
    #[serde(default = "default_true")]
    pub outgoing: bool,
    #[serde(default)]
    pub regex: Option<String>,
    #[serde(default)]
    pub only_commands: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HikkaLoopDto {
    pub name: String,
    pub interval_secs: u64,
    #[serde(default = "default_true")]
    pub autostart: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HikkaModuleDto {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub strings: BTreeMap<String, String>,
    #[serde(default)]
    pub strings_ru: BTreeMap<String, String>,
    #[serde(default)]
    pub commands: Vec<HikkaCommandDto>,
    #[serde(default)]
    pub watchers: Vec<HikkaWatcherDto>,
    #[serde(default)]
    pub loops: Vec<HikkaLoopDto>,
    #[serde(default)]
    pub config: Vec<HikkaConfigDto>,
}

/// Convert Hikka validator DTO into native `xiks_types::Validator` + `secret` flag.
pub fn convert_hikka_validator(dto: &HikkaValidatorDto) -> (Validator, bool) {
    match dto {
        HikkaValidatorDto::String { length } => (
            Validator::String {
                min_len: None,
                max_len: *length,
            },
            false,
        ),
        HikkaValidatorDto::Integer { minimum, maximum } => (
            Validator::Integer {
                min: *minimum,
                max: *maximum,
            },
            false,
        ),
        HikkaValidatorDto::Float { minimum, maximum } => (
            Validator::Float {
                min: *minimum,
                max: *maximum,
            },
            false,
        ),
        HikkaValidatorDto::Boolean => (Validator::Boolean, false),
        HikkaValidatorDto::Choice { options } => (
            Validator::Choice {
                options: options.clone(),
            },
            false,
        ),
        HikkaValidatorDto::Series {
            min_len,
            max_len,
            inner,
        } => (
            Validator::Series {
                min_len: *min_len,
                max_len: *max_len,
                item: inner
                    .as_ref()
                    .map(|v| Box::new(convert_hikka_validator(v).0)),
            },
            false,
        ),
        HikkaValidatorDto::Hidden { inner } => {
            let v = inner
                .as_ref()
                .map(|i| convert_hikka_validator(i).0)
                .unwrap_or(Validator::Any);
            (v, true)
        }
        HikkaValidatorDto::RegExp { regex } => (
            Validator::Regex {
                pattern: regex.clone(),
            },
            false,
        ),
        HikkaValidatorDto::Link => (Validator::Link, false),
        HikkaValidatorDto::TelegramId => (Validator::TelegramId, false),
        HikkaValidatorDto::Union { validators } => (
            Validator::AnyOf {
                validators: validators
                    .iter()
                    .map(|v| convert_hikka_validator(v).0)
                    .collect(),
            },
            false,
        ),
        HikkaValidatorDto::Any => (Validator::Any, false),
    }
}

/// Translate Hikka / FTG / Dragon metadata into a full Xiks `ModuleManifest`.
pub fn hikka_to_manifest(dto: &HikkaModuleDto, dialect: CompatDialect) -> ModuleManifest {
    let source_kind = match dialect {
        CompatDialect::DragonPyrogram => ModuleSourceKind::PyrogramBridge,
        CompatDialect::Hikka
        | CompatDialect::FriendlyTelegram
        | CompatDialect::GeekTg
        | CompatDialect::Heroku => ModuleSourceKind::HikkaBridge,
        CompatDialect::TelethonGeneric | CompatDialect::Auto => ModuleSourceKind::ExternalBridge,
    };

    let mut manifest = ModuleManifest::new(
        dto.id.clone(),
        dto.name.clone(),
        if dto.version.is_empty() {
            "1.0.0".into()
        } else {
            dto.version.clone()
        },
    );
    manifest.author = dto.author.clone();
    manifest.category = "compat".into();
    manifest.source_kind = source_kind;
    manifest.icon = Some("🐍".into());
    manifest.description = LocalizedText::new(dto.description.clone());
    manifest.capabilities = CapabilitySet::from_caps([
        Capability::Storage,
        Capability::InlineUi,
        Capability::TelegramSend,
        Capability::TelegramMutate,
        Capability::TelegramRead,
        Capability::Network,
    ]);

    manifest.commands = dto
        .commands
        .iter()
        .map(|cmd| {
            let mut summary = LocalizedText::new(cmd.doc.clone());
            if let Some(ru) = &cmd.ru_doc {
                summary = summary.with("ru", ru.clone());
            }
            let level = match cmd
                .security
                .as_deref()
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("public") | Some("all") | Some("unrestricted") => SecurityLevel::Public,
                Some("sudo") | Some("support") | Some("trusted") => SecurityLevel::Sudo,
                Some("owner") => SecurityLevel::Owner,
                _ if cmd.sudo => SecurityLevel::Sudo,
                _ if !cmd.owner_only => SecurityLevel::Public,
                _ => SecurityLevel::Owner,
            };
            let mut spec = CommandSpec::new(cmd.name.clone(), summary)
                .with_aliases(cmd.aliases.clone())
                .with_security(SecurityRule {
                    level,
                    ..Default::default()
                });
            if let Some(usage) = &cmd.usage {
                spec = spec.with_usage(usage.clone());
            }
            spec
        })
        .collect();

    manifest.watchers = dto
        .watchers
        .iter()
        .map(|w| WatcherSpec {
            id: w.id.clone(),
            description: LocalizedText::new(w.id.clone()),
            filter: WatcherFilter {
                incoming: w.incoming,
                outgoing: w.outgoing,
                regex: w.regex.clone(),
                chat_ids: Vec::new(),
                only_commands: w.only_commands,
            },
        })
        .collect();

    manifest.loops = dto
        .loops
        .iter()
        .map(|l| LoopSpec {
            name: l.name.clone(),
            interval_secs: l.interval_secs.max(1),
            autostart: l.autostart,
        })
        .collect();

    manifest.config_schema = ConfigSchema::new(
        dto.config
            .iter()
            .map(|c| {
                let (validator, secret) = c
                    .validator
                    .as_ref()
                    .map(convert_hikka_validator)
                    .unwrap_or((Validator::Any, false));
                let mut desc = LocalizedText::new(c.doc.clone());
                if let Some(ru) = &c.doc_ru {
                    desc = desc.with("ru", ru.clone());
                }
                let mut field = ConfigField::new(c.option.clone(), c.default.clone(), desc)
                    .with_validator(validator);
                if secret {
                    field = field.secret();
                }
                field
            })
            .collect(),
    );

    manifest
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HikkaButtonDto {
    pub text: String,
    #[serde(default)]
    pub callback_id: Option<String>,
    #[serde(default)]
    pub payload: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
}

/// Convert Hikka `self.inline.form(text=..., reply_markup=[...])` payload into Xiks `UiView::Form`.
pub fn hikka_form_to_ui_view(
    title: impl Into<String>,
    html_text: &str,
    markup: &[Vec<HikkaButtonDto>],
) -> UiView {
    let rows = markup
        .iter()
        .map(|row| {
            row.iter()
                .map(|btn| {
                    if let Some(url) = &btn.url {
                        UiButton::url(btn.text.clone(), url.clone())
                    } else if let Some(action) = &btn.action {
                        match action.as_str() {
                            "close" => UiButton::builtin(btn.text.clone(), BuiltinAction::Close),
                            "back" => UiButton::builtin(btn.text.clone(), BuiltinAction::Back),
                            other => UiButton::callback(
                                btn.text.clone(),
                                format!("hikka_action:{other}"),
                                btn.payload.clone().unwrap_or_default(),
                            ),
                        }
                    } else {
                        UiButton::callback(
                            btn.text.clone(),
                            btn.callback_id.clone().unwrap_or_else(|| "cb".into()),
                            btn.payload.clone().unwrap_or_default(),
                        )
                    }
                })
                .collect()
        })
        .collect();

    UiView::Form(FormView {
        title: title.into(),
        subtitle: None,
        body: parse_telegram_html(html_text),
        rows,
        footer: None,
    })
}
