use crate::i18n::LocalizedText;
use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Dynamic configuration value persisted per module setting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(untagged)]
pub enum ConfigValue {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    List(Vec<String>),
}

impl ConfigValue {
    pub fn kind_name(&self) -> &'static str {
        match self {
            ConfigValue::Null => "null",
            ConfigValue::Bool(_) => "bool",
            ConfigValue::Int(_) => "int",
            ConfigValue::Float(_) => "float",
            ConfigValue::String(_) => "string",
            ConfigValue::List(_) => "list",
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            ConfigValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            ConfigValue::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            ConfigValue::Float(f) => Some(*f),
            ConfigValue::Int(i) => Some(*i as f64),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            ConfigValue::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[String]> {
        match self {
            ConfigValue::List(items) => Some(items),
            _ => None,
        }
    }

    pub fn display_compact(&self, secret: bool) -> String {
        if secret {
            return match self {
                ConfigValue::Null => "null".into(),
                ConfigValue::String(s) if s.is_empty() => "(empty)".into(),
                _ => "••••••••".into(),
            };
        }
        match self {
            ConfigValue::Null => "null".into(),
            ConfigValue::Bool(b) => {
                if *b {
                    "true".into()
                } else {
                    "false".into()
                }
            }
            ConfigValue::Int(i) => i.to_string(),
            ConfigValue::Float(f) => format!("{f:.2}"),
            ConfigValue::String(s) => {
                if s.is_empty() {
                    "(empty)".into()
                } else {
                    s.clone()
                }
            }
            ConfigValue::List(items) => format!("[{}]", items.join(", ")),
        }
    }
}

/// Declarative configuration validators mirroring Hikka's `loader.validators`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Validator {
    #[default]
    Any,
    Boolean,
    String {
        #[serde(default)]
        min_len: Option<usize>,
        #[serde(default)]
        max_len: Option<usize>,
    },
    Integer {
        #[serde(default)]
        min: Option<i64>,
        #[serde(default)]
        max: Option<i64>,
    },
    Float {
        #[serde(default)]
        min: Option<f64>,
        #[serde(default)]
        max: Option<f64>,
    },
    Choice {
        options: Vec<String>,
    },
    Series {
        #[serde(default)]
        min_len: Option<usize>,
        #[serde(default)]
        max_len: Option<usize>,
        #[serde(default)]
        item: Option<Box<Validator>>,
    },
    Regex {
        pattern: String,
    },
    Link,
    TelegramId,
    AnyOf {
        validators: Vec<Validator>,
    },
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ValidationError {
    #[error("type mismatch: expected {expected}, got {actual}")]
    TypeMismatch { expected: String, actual: String },
    #[error("value {value} is below minimum {min}")]
    TooSmall { value: String, min: String },
    #[error("value {value} exceeds maximum {max}")]
    TooLarge { value: String, max: String },
    #[error("length {len} is shorter than {min}")]
    TooShort { len: usize, min: usize },
    #[error("length {len} exceeds {max}")]
    TooLong { len: usize, max: usize },
    #[error("value '{value}' is not one of allowed choices: {choices}")]
    InvalidChoice { value: String, choices: String },
    #[error("value does not match pattern '{pattern}'")]
    RegexMismatch { pattern: String },
    #[error("invalid regex validator '{pattern}': {error}")]
    InvalidRegex { pattern: String, error: String },
    #[error("value '{value}' is not a valid http(s) URL")]
    InvalidLink { value: String },
    #[error("value did not satisfy any allowed validator")]
    UnionMismatch,
}

impl Validator {
    pub fn validate(&self, value: &ConfigValue) -> Result<(), ValidationError> {
        match self {
            Validator::Any => Ok(()),
            Validator::Boolean => match value {
                ConfigValue::Bool(_) => Ok(()),
                other => Err(ValidationError::TypeMismatch {
                    expected: "bool".into(),
                    actual: other.kind_name().into(),
                }),
            },
            Validator::String { min_len, max_len } => {
                let s = value
                    .as_str()
                    .ok_or_else(|| ValidationError::TypeMismatch {
                        expected: "string".into(),
                        actual: value.kind_name().into(),
                    })?;
                let char_len = s.chars().count();
                if let Some(min) = min_len
                    && char_len < *min
                {
                    return Err(ValidationError::TooShort {
                        len: char_len,
                        min: *min,
                    });
                }
                if let Some(max) = max_len
                    && char_len > *max
                {
                    return Err(ValidationError::TooLong {
                        len: char_len,
                        max: *max,
                    });
                }
                Ok(())
            }
            Validator::Integer { min, max } => {
                let n = value
                    .as_i64()
                    .ok_or_else(|| ValidationError::TypeMismatch {
                        expected: "int".into(),
                        actual: value.kind_name().into(),
                    })?;
                if let Some(min) = min
                    && n < *min
                {
                    return Err(ValidationError::TooSmall {
                        value: n.to_string(),
                        min: min.to_string(),
                    });
                }
                if let Some(max) = max
                    && n > *max
                {
                    return Err(ValidationError::TooLarge {
                        value: n.to_string(),
                        max: max.to_string(),
                    });
                }
                Ok(())
            }
            Validator::Float { min, max } => {
                let n = value
                    .as_f64()
                    .ok_or_else(|| ValidationError::TypeMismatch {
                        expected: "float".into(),
                        actual: value.kind_name().into(),
                    })?;
                if let Some(min) = min
                    && n < *min
                {
                    return Err(ValidationError::TooSmall {
                        value: n.to_string(),
                        min: min.to_string(),
                    });
                }
                if let Some(max) = max
                    && n > *max
                {
                    return Err(ValidationError::TooLarge {
                        value: n.to_string(),
                        max: max.to_string(),
                    });
                }
                Ok(())
            }
            Validator::Choice { options } => {
                let s = value
                    .as_str()
                    .ok_or_else(|| ValidationError::TypeMismatch {
                        expected: "string choice".into(),
                        actual: value.kind_name().into(),
                    })?;
                if options.iter().any(|opt| opt == s) {
                    Ok(())
                } else {
                    Err(ValidationError::InvalidChoice {
                        value: s.into(),
                        choices: options.join(", "),
                    })
                }
            }
            Validator::Series {
                min_len,
                max_len,
                item,
            } => {
                let list = value
                    .as_list()
                    .ok_or_else(|| ValidationError::TypeMismatch {
                        expected: "list".into(),
                        actual: value.kind_name().into(),
                    })?;
                if let Some(min) = min_len
                    && list.len() < *min
                {
                    return Err(ValidationError::TooShort {
                        len: list.len(),
                        min: *min,
                    });
                }
                if let Some(max) = max_len
                    && list.len() > *max
                {
                    return Err(ValidationError::TooLong {
                        len: list.len(),
                        max: *max,
                    });
                }
                if let Some(item_validator) = item {
                    for entry in list {
                        item_validator.validate(&ConfigValue::String(entry.clone()))?;
                    }
                }
                Ok(())
            }
            Validator::Regex { pattern } => {
                let s = value
                    .as_str()
                    .ok_or_else(|| ValidationError::TypeMismatch {
                        expected: "string".into(),
                        actual: value.kind_name().into(),
                    })?;
                let re = Regex::new(pattern).map_err(|e| ValidationError::InvalidRegex {
                    pattern: pattern.clone(),
                    error: e.to_string(),
                })?;
                if re.is_match(s) {
                    Ok(())
                } else {
                    Err(ValidationError::RegexMismatch {
                        pattern: pattern.clone(),
                    })
                }
            }
            Validator::Link => {
                let s = value
                    .as_str()
                    .ok_or_else(|| ValidationError::TypeMismatch {
                        expected: "url string".into(),
                        actual: value.kind_name().into(),
                    })?;
                if (s.starts_with("https://") || s.starts_with("http://"))
                    && s.len() > 10
                    && !s.contains(' ')
                {
                    Ok(())
                } else {
                    Err(ValidationError::InvalidLink { value: s.into() })
                }
            }
            Validator::TelegramId => {
                let n = value
                    .as_i64()
                    .ok_or_else(|| ValidationError::TypeMismatch {
                        expected: "telegram id (int)".into(),
                        actual: value.kind_name().into(),
                    })?;
                if n == 0 {
                    return Err(ValidationError::TooSmall {
                        value: "0".into(),
                        min: "non-zero".into(),
                    });
                }
                Ok(())
            }
            Validator::AnyOf { validators } => {
                for inner in validators {
                    if inner.validate(value).is_ok() {
                        return Ok(());
                    }
                }
                Err(ValidationError::UnionMismatch)
            }
        }
    }

    /// Parse human-entered text according to this validator.
    pub fn parse_text(&self, raw: &str) -> Result<ConfigValue, ValidationError> {
        let trimmed = raw.trim();
        let candidate = match self {
            Validator::Boolean => match trimmed.to_lowercase().as_str() {
                "true" | "1" | "yes" | "on" | "да" => ConfigValue::Bool(true),
                "false" | "0" | "no" | "off" | "нет" => ConfigValue::Bool(false),
                _ => {
                    return Err(ValidationError::TypeMismatch {
                        expected: "bool (true/false)".into(),
                        actual: trimmed.into(),
                    });
                }
            },
            Validator::Integer { .. } | Validator::TelegramId => {
                let parsed = trimmed
                    .parse::<i64>()
                    .map_err(|_| ValidationError::TypeMismatch {
                        expected: "integer".into(),
                        actual: trimmed.into(),
                    })?;
                ConfigValue::Int(parsed)
            }
            Validator::Float { .. } => {
                let parsed = trimmed
                    .parse::<f64>()
                    .map_err(|_| ValidationError::TypeMismatch {
                        expected: "float".into(),
                        actual: trimmed.into(),
                    })?;
                ConfigValue::Float(parsed)
            }
            Validator::Series { .. } => {
                if trimmed.is_empty() {
                    ConfigValue::List(Vec::new())
                } else if trimmed.starts_with('[')
                    && let Ok(list) = serde_json::from_str::<Vec<String>>(trimmed)
                {
                    ConfigValue::List(list)
                } else {
                    ConfigValue::List(
                        trimmed
                            .split(',')
                            .map(|part| part.trim().to_string())
                            .filter(|part| !part.is_empty())
                            .collect(),
                    )
                }
            }
            Validator::AnyOf { validators } => {
                for inner in validators {
                    if let Ok(parsed) = inner.parse_text(raw) {
                        return Ok(parsed);
                    }
                }
                return Err(ValidationError::UnionMismatch);
            }
            _ => ConfigValue::String(raw.to_string()),
        };
        self.validate(&candidate)?;
        Ok(candidate)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigField {
    pub key: String,
    pub default: ConfigValue,
    #[serde(default)]
    pub description: LocalizedText,
    #[serde(default)]
    pub validator: Validator,
    #[serde(default)]
    pub secret: bool,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub requires_restart: bool,
}

impl ConfigField {
    pub fn new(
        key: impl Into<String>,
        default: ConfigValue,
        description: impl Into<LocalizedText>,
    ) -> Self {
        Self {
            key: key.into(),
            default,
            description: description.into(),
            validator: Validator::Any,
            secret: false,
            group: None,
            requires_restart: false,
        }
    }

    pub fn with_validator(mut self, validator: Validator) -> Self {
        self.validator = validator;
        self
    }

    pub fn secret(mut self) -> Self {
        self.secret = true;
        self
    }

    pub fn with_group(mut self, group: impl Into<String>) -> Self {
        self.group = Some(group.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ConfigSchema {
    #[serde(default)]
    pub fields: Vec<ConfigField>,
}

impl ConfigSchema {
    pub fn new(fields: Vec<ConfigField>) -> Self {
        Self { fields }
    }

    pub fn field(&self, key: &str) -> Option<&ConfigField> {
        self.fields.iter().find(|f| f.key == key)
    }
}
