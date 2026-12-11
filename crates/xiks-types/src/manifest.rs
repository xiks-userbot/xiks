use crate::config::ConfigSchema;
use crate::i18n::LocalizedText;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Fine-grained capability permissions enforced by `SecurityManager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    TelegramRead,
    TelegramSend,
    TelegramMutate,
    TelegramRawTl,
    Storage,
    InlineUi,
    Network,
    Scheduler,
    HostControl,
}

impl Capability {
    pub fn all() -> &'static [Capability] {
        &[
            Capability::TelegramRead,
            Capability::TelegramSend,
            Capability::TelegramMutate,
            Capability::TelegramRawTl,
            Capability::Storage,
            Capability::InlineUi,
            Capability::Network,
            Capability::Scheduler,
            Capability::HostControl,
        ]
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Capability::TelegramRead => "telegram_read",
            Capability::TelegramSend => "telegram_send",
            Capability::TelegramMutate => "telegram_mutate",
            Capability::TelegramRawTl => "telegram_raw_tl",
            Capability::Storage => "storage",
            Capability::InlineUi => "inline_ui",
            Capability::Network => "network",
            Capability::Scheduler => "scheduler",
            Capability::HostControl => "host_control",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CapabilitySet(pub BTreeSet<Capability>);

impl CapabilitySet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_caps(caps: impl IntoIterator<Item = Capability>) -> Self {
        Self(caps.into_iter().collect())
    }

    pub fn all_capabilities() -> Self {
        Self::from_caps(Capability::all().iter().copied())
    }

    pub fn with(mut self, cap: Capability) -> Self {
        self.0.insert(cap);
        self
    }

    pub fn contains(&self, cap: Capability) -> bool {
        self.0.contains(&cap)
    }
}

/// Simplified access control tiers (`Owner < Sudo < Public < Disabled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SecurityLevel {
    #[default]
    Owner,
    Sudo,
    Public,
    Disabled,
}

impl<'de> Deserialize<'de> for SecurityLevel {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        match raw.trim().to_ascii_lowercase().as_str() {
            "owner" => Ok(Self::Owner),
            // Legacy Hikka/Xiks tiers collapsed cleanly into Sudo.
            "sudo" | "support" | "trusted" => Ok(Self::Sudo),
            "public" | "all" | "everyone" | "unrestricted" => Ok(Self::Public),
            "disabled" => Ok(Self::Disabled),
            other => Err(serde::de::Error::unknown_variant(
                other,
                &["owner", "sudo", "public", "disabled"],
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ChatScope {
    #[default]
    Any,
    PrivateOnly,
    GroupsOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SecurityRule {
    pub level: SecurityLevel,
    #[serde(default)]
    pub chat_scope: ChatScope,
    #[serde(default)]
    pub inline_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ArgSpec {
    pub name: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub description: LocalizedText,
}

impl ArgSpec {
    pub fn required(name: impl Into<String>, description: impl Into<LocalizedText>) -> Self {
        Self {
            name: name.into(),
            required: true,
            description: description.into(),
        }
    }

    pub fn optional(name: impl Into<String>, description: impl Into<LocalizedText>) -> Self {
        Self {
            name: name.into(),
            required: false,
            description: description.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FlagSpec {
    pub name: String,
    #[serde(default)]
    pub short: Option<char>,
    #[serde(default)]
    pub takes_value: bool,
    #[serde(default)]
    pub description: LocalizedText,
}

impl FlagSpec {
    pub fn switch(
        name: impl Into<String>,
        short: Option<char>,
        description: impl Into<LocalizedText>,
    ) -> Self {
        Self {
            name: name.into(),
            short,
            takes_value: false,
            description: description.into(),
        }
    }

    pub fn option(
        name: impl Into<String>,
        short: Option<char>,
        description: impl Into<LocalizedText>,
    ) -> Self {
        Self {
            name: name.into(),
            short,
            takes_value: true,
            description: description.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub summary: LocalizedText,
    #[serde(default)]
    pub usage: Option<String>,
    #[serde(default)]
    pub args: Vec<ArgSpec>,
    #[serde(default)]
    pub flags: Vec<FlagSpec>,
    #[serde(default)]
    pub security: SecurityRule,
    #[serde(default)]
    pub hidden: bool,
}

impl CommandSpec {
    pub fn new(name: impl Into<String>, summary: impl Into<LocalizedText>) -> Self {
        Self {
            name: name.into().to_lowercase(),
            aliases: Vec::new(),
            summary: summary.into(),
            usage: None,
            args: Vec::new(),
            flags: Vec::new(),
            security: SecurityRule::default(),
            hidden: false,
        }
    }

    pub fn with_aliases(mut self, aliases: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.aliases = aliases
            .into_iter()
            .map(|s| s.into().to_lowercase())
            .collect();
        self
    }

    pub fn with_usage(mut self, usage: impl Into<String>) -> Self {
        self.usage = Some(usage.into());
        self
    }

    pub fn with_args(mut self, args: impl IntoIterator<Item = ArgSpec>) -> Self {
        self.args = args.into_iter().collect();
        self
    }

    pub fn with_flags(mut self, flags: impl IntoIterator<Item = FlagSpec>) -> Self {
        self.flags = flags.into_iter().collect();
        self
    }

    pub fn with_security(mut self, security: SecurityRule) -> Self {
        self.security = security;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WatcherFilter {
    #[serde(default)]
    pub incoming: bool,
    #[serde(default)]
    pub outgoing: bool,
    #[serde(default)]
    pub regex: Option<String>,
    #[serde(default)]
    pub chat_ids: Vec<i64>,
    #[serde(default)]
    pub only_commands: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatcherSpec {
    pub id: String,
    #[serde(default)]
    pub description: LocalizedText,
    #[serde(default)]
    pub filter: WatcherFilter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopSpec {
    pub name: String,
    pub interval_secs: u64,
    #[serde(default)]
    pub autostart: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineHandlerSpec {
    pub name: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub description: LocalizedText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ModuleSourceKind {
    #[default]
    Builtin,
    Wasm,
    HikkaBridge,
    PyrogramBridge,
    ExternalBridge,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModuleManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub description: LocalizedText,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub source_kind: ModuleSourceKind,
    #[serde(default)]
    pub capabilities: CapabilitySet,
    #[serde(default)]
    pub commands: Vec<CommandSpec>,
    #[serde(default)]
    pub watchers: Vec<WatcherSpec>,
    #[serde(default)]
    pub loops: Vec<LoopSpec>,
    #[serde(default)]
    pub inline_handlers: Vec<InlineHandlerSpec>,
    #[serde(default)]
    pub config_schema: ConfigSchema,
}

impl ModuleManifest {
    pub fn new(id: impl Into<String>, name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            version: version.into(),
            author: String::new(),
            category: "general".into(),
            description: LocalizedText::default(),
            icon: None,
            source_kind: ModuleSourceKind::Builtin,
            capabilities: CapabilitySet::new(),
            commands: Vec::new(),
            watchers: Vec::new(),
            loops: Vec::new(),
            inline_handlers: Vec::new(),
            config_schema: ConfigSchema::default(),
        }
    }
}
