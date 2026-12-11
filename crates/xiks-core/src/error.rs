use thiserror::Error;
use xiks_types::{Capability, ValidationError};

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("storage error: {0}")]
    Storage(#[from] rusqlite::Error),

    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("validation error: {0}")]
    Validation(#[from] ValidationError),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("permission denied: module '{module_id}' lacks capability '{capability:?}'")]
    MissingCapability {
        module_id: String,
        capability: Capability,
    },

    #[error("access denied: {reason}")]
    AccessDenied { reason: String },

    #[error("module '{0}' not found")]
    UnknownModule(String),

    #[error("module '{0}' is already loaded")]
    ModuleAlreadyLoaded(String),

    #[error("unknown config key '{key}' on module '{module_id}'")]
    UnknownConfigKey { module_id: String, key: String },

    #[error("unknown command '{0}'")]
    UnknownCommand(String),

    #[error("telegram error: {0}")]
    Telegram(String),

    #[error("ui session error: {0}")]
    Ui(String),

    #[error("http error: {0}")]
    Http(String),

    #[error("plugin '{module_id}' failed: {message}")]
    Plugin { module_id: String, message: String },
}

pub type Result<T> = std::result::Result<T, CoreError>;
