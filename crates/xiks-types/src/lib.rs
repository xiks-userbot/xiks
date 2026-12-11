pub mod config;
pub mod events;
pub mod i18n;
pub mod manifest;
pub mod theme;
pub mod ui;

pub use config::{ConfigField, ConfigSchema, ConfigValue, ValidationError, Validator};
pub use events::{
    CallbackEvent, ChatKind, CommandInvocation, DownloadedMedia, IncomingMessage, InlineQueryEvent,
    PeerInfo, SendOptions, SentMessage,
};
pub use i18n::LocalizedText;
pub use manifest::{
    ArgSpec, Capability, CapabilitySet, ChatScope, CommandSpec, FlagSpec, InlineHandlerSpec,
    LoopSpec, ModuleManifest, ModuleSourceKind, SecurityLevel, SecurityRule, WatcherFilter,
    WatcherSpec,
};
pub use theme::{FrameStyle, IconBadge, IconPack, ThemeSpec};
pub use ui::{
    BuiltinAction, ButtonStyle, CardField, CardStatus, CardView, FormView, GallerySlide,
    GalleryView, InlineResultItem, ListEntry, PagedListView, RichBuilder, RichText, TextEntity,
    TextEntityKind, UiButton, UiButtonAction, UiOutputMode, UiView, escape_html,
    parse_telegram_html, utf16_len,
};

use serde::{Deserialize, Serialize};

/// Controls who is allowed to interact with inline UI buttons and callbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UiAccessPolicy {
    /// Only the userbot owner may click interactive UI buttons.
    Owner,
    /// Userbot owner and whichever user opened the UI session may click its buttons.
    Caller,
    /// Userbot owner and Sudo users (default).
    #[default]
    Sudo,
    /// Everyone in the chat may interact with UI buttons.
    Public,
}

impl<'de> Deserialize<'de> for UiAccessPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).ok_or_else(|| {
            serde::de::Error::unknown_variant(&raw, &["owner", "caller", "sudo", "public"])
        })
    }
}

impl UiAccessPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Caller => "caller",
            Self::Sudo => "sudo",
            Self::Public => "public",
        }
    }

    pub fn options() -> Vec<String> {
        vec![
            "owner".into(),
            "caller".into(),
            "sudo".into(),
            "public".into(),
        ]
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_lowercase().as_str() {
            "owner" => Some(Self::Owner),
            "caller" | "session" | "author" => Some(Self::Caller),
            "sudo" | "support" | "trusted" => Some(Self::Sudo),
            "public" | "all" | "everyone" => Some(Self::Public),
            _ => None,
        }
    }

    pub fn allows(self, actor_user_id: i64, session_owner_id: i64, level: SecurityLevel) -> bool {
        if level == SecurityLevel::Owner {
            return true;
        }
        match self {
            Self::Owner => false,
            Self::Caller => actor_user_id == session_owner_id,
            Self::Sudo => level <= SecurityLevel::Sudo,
            Self::Public => true,
        }
    }
}

/// Controls which users (besides the userbot owner) are allowed to invoke commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CommandAccessPolicy {
    /// Only the userbot owner may trigger commands (ignores `.sudo`, `Public`, and sudoers rules).
    Owner,
    /// Userbot owner and Sudo users / targeted sudoers grants (default).
    #[default]
    Sudo,
    /// Anyone in the chat may invoke permitted (non-owner) commands.
    Public,
}

impl<'de> Deserialize<'de> for CommandAccessPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw)
            .ok_or_else(|| serde::de::Error::unknown_variant(&raw, &["owner", "sudo", "public"]))
    }
}

impl CommandAccessPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Sudo => "sudo",
            Self::Public => "public",
        }
    }

    pub fn options() -> Vec<String> {
        vec!["owner".into(), "sudo".into(), "public".into()]
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_lowercase().as_str() {
            "owner" | "only_me" | "self" => Some(Self::Owner),
            "sudo" | "support" | "trusted" => Some(Self::Sudo),
            "public" | "all" | "everyone" => Some(Self::Public),
            _ => None,
        }
    }

    pub fn allows_level(self, level: SecurityLevel) -> bool {
        if level == SecurityLevel::Owner {
            return true;
        }
        match self {
            Self::Owner => false,
            Self::Sudo => level <= SecurityLevel::Sudo,
            Self::Public => true,
        }
    }
}

/// Snapshot of global userbot settings readable by modules and plugins.
fn default_plugins_dir() -> String {
    "plugins".into()
}

fn default_data_dir() -> String {
    "data".into()
}

fn default_config_path() -> String {
    "xiks.toml".into()
}

fn default_auto_clean_ui() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreInfo {
    pub version: String,
    pub prefixes: Vec<String>,
    pub language: String,
    pub theme_id: String,
    pub inline_bot_username: Option<String>,
    pub owner_id: i64,
    #[serde(default)]
    pub ui_access: UiAccessPolicy,
    #[serde(default)]
    pub command_access: CommandAccessPolicy,
    #[serde(default = "default_auto_clean_ui")]
    pub auto_clean_ui: bool,
    #[serde(default = "default_plugins_dir")]
    pub plugins_dir: String,
    #[serde(default = "default_data_dir")]
    pub data_dir: String,
    #[serde(default = "default_config_path")]
    pub config_path: String,
}

impl Default for CoreInfo {
    fn default() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            prefixes: vec![".".into()],
            language: "ru".into(),
            theme_id: "aurora".into(),
            inline_bot_username: None,
            owner_id: 0,
            ui_access: UiAccessPolicy::default(),
            command_access: CommandAccessPolicy::default(),
            auto_clean_ui: default_auto_clean_ui(),
            plugins_dir: default_plugins_dir(),
            data_dir: default_data_dir(),
            config_path: default_config_path(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_offsets_handle_cyrillic_and_surrogate_emoji() {
        // 🚀 takes 2 UTF-16 code units; "Привет" takes 6 UTF-16 code units.
        let mut rb = RichBuilder::new();
        rb.text("🚀 ")
            .bold("Привет")
            .text(" ")
            .custom_emoji(123456789, "✨")
            .text(" ")
            .code("xiks");
        let rich = rb.build();

        assert_eq!(rich.entities.len(), 3);
        // "🚀 " => 2 + 1 = 3 UTF-16 units
        assert_eq!(rich.entities[0].offset, 3);
        assert_eq!(rich.entities[0].length, 6);
        assert_eq!(rich.entities[0].kind, TextEntityKind::Bold);

        // "🚀 Привет " => 3 + 6 + 1 = 10; "✨" => 1 UTF-16 unit
        assert_eq!(rich.entities[1].offset, 10);
        assert_eq!(rich.entities[1].length, 1);
        assert_eq!(
            rich.entities[1].kind,
            TextEntityKind::CustomEmoji {
                document_id: 123456789
            }
        );

        // "🚀 Привет ✨ " => 12; "xiks" => 4
        assert_eq!(rich.entities[2].offset, 12);
        assert_eq!(rich.entities[2].length, 4);
        assert_eq!(rich.entities[2].kind, TextEntityKind::Code);
    }

    #[test]
    fn html_parser_handles_nested_entities_quotes_and_custom_emoji() {
        let html = r#"<tg-emoji emoji-id="555">⚡</tg-emoji> <b>Xiks &amp; Core</b><br><blockquote expandable><i>Привет</i> <a href="https://example.com">link</a></blockquote>"#;
        let rich = parse_telegram_html(html);
        assert_eq!(rich.text, "⚡ Xiks & Core\nПривет link");
        assert!(
            rich.entities
                .iter()
                .any(|e| matches!(e.kind, TextEntityKind::CustomEmoji { document_id: 555 }))
        );
        assert!(
            rich.entities
                .iter()
                .any(|e| matches!(e.kind, TextEntityKind::Blockquote { collapsed: true }))
        );
        assert!(rich.entities.iter().any(|e| matches!(
            &e.kind,
            TextEntityKind::TextUrl { url } if url == "https://example.com"
        )));
    }

    #[test]
    fn validators_parse_and_check_bounds() {
        let int_val = Validator::Integer {
            min: Some(1),
            max: Some(10),
        };
        assert_eq!(int_val.parse_text("7").unwrap(), ConfigValue::Int(7));
        assert!(int_val.parse_text("11").is_err());

        let series_val = Validator::Series {
            min_len: Some(1),
            max_len: Some(3),
            item: Some(Box::new(Validator::Link)),
        };
        assert!(series_val.parse_text("https://a.ru, https://b.ru").is_ok());
        assert!(series_val.parse_text("not-a-url").is_err());
    }

    #[test]
    fn localized_text_resolves_with_fallback() {
        let text = LocalizedText::new("Settings").with("ru", "Настройки");
        assert_eq!(text.resolve("ru-RU"), "Настройки");
        assert_eq!(text.resolve("de"), "Settings");
    }

    #[test]
    fn rich_text_trimmed_clamps_entities_and_filters_invalid_nesting() {
        let mut inner = RichBuilder::new();
        inner.kv("Prefixes", ">").kv("Inline Bot", "xiks_bot");

        let mut outer = RichBuilder::new();
        outer
            .text("  \n")
            .blockquote(true, |b| {
                b.append_rich(&inner.build());
            })
            .text("\n\n");

        let safe = outer.build().trimmed();
        assert_eq!(safe.text, safe.text.trim());
        let max_u16 = safe.utf16_len();
        assert!(!safe.entities.is_empty());
        for ent in &safe.entities {
            assert!(ent.offset >= 0);
            assert!(ent.length > 0);
            assert!(ent.offset + ent.length <= max_u16);
        }

        // Bold nested inside Code must be stripped cleanly while Code itself remains valid.
        let nested = RichText {
            text: "🚀 code\n".into(),
            entities: vec![
                TextEntity {
                    offset: 3,
                    length: 5,
                    kind: TextEntityKind::Code,
                },
                TextEntity {
                    offset: 3,
                    length: 4,
                    kind: TextEntityKind::Bold,
                },
            ],
        };
        let safe_nested = nested.trimmed();
        assert_eq!(safe_nested.text, "🚀 code");
        assert_eq!(safe_nested.entities.len(), 1);
        assert_eq!(safe_nested.entities[0].kind, TextEntityKind::Code);
        assert_eq!(safe_nested.entities[0].offset, 3);
        assert_eq!(safe_nested.entities[0].length, 4);
    }

    #[test]
    fn legacy_support_and_trusted_deserialize_as_sudo() {
        let lvl_sup: SecurityLevel = serde_json::from_str("\"support\"").unwrap();
        let lvl_tr: SecurityLevel = serde_json::from_str("\"trusted\"").unwrap();
        assert_eq!(lvl_sup, SecurityLevel::Sudo);
        assert_eq!(lvl_tr, SecurityLevel::Sudo);

        let ui_sup: UiAccessPolicy = serde_json::from_str("\"support\"").unwrap();
        let ui_tr: UiAccessPolicy = serde_json::from_str("\"trusted\"").unwrap();
        assert_eq!(ui_sup, UiAccessPolicy::Sudo);
        assert_eq!(ui_tr, UiAccessPolicy::Sudo);

        let cmd_sup: CommandAccessPolicy = serde_json::from_str("\"support\"").unwrap();
        let cmd_tr: CommandAccessPolicy = serde_json::from_str("\"trusted\"").unwrap();
        assert_eq!(cmd_sup, CommandAccessPolicy::Sudo);
        assert_eq!(cmd_tr, CommandAccessPolicy::Sudo);
    }

    #[test]
    fn normalize_owner_promotes_saved_messages_and_owner_sender() {
        // Saved Messages with raw `out = false` and `sender_id = None`
        let mut saved = IncomingMessage {
            chat_id: 42,
            chat_kind: ChatKind::Private,
            chat_title: None,
            message_id: 10,
            sender_id: None,
            sender_name: None,
            sender_username: None,
            is_outgoing: false,
            text: ".ping".into(),
            reply_to_msg_id: None,
            timestamp: 1,
        };
        saved.normalize_owner(42);
        assert!(saved.is_outgoing);
        assert_eq!(saved.sender_id, Some(42));

        // Group message where `sender_id == owner_id` even if raw `out = false`
        let mut grp = IncomingMessage {
            chat_id: -100123,
            chat_kind: ChatKind::Supergroup,
            sender_id: Some(42),
            is_outgoing: false,
            ..saved.clone()
        };
        grp.normalize_owner(42);
        assert!(grp.is_outgoing);

        // Friend message in a group must remain non-outgoing
        let mut friend = IncomingMessage {
            chat_id: -100123,
            chat_kind: ChatKind::Supergroup,
            sender_id: Some(99),
            is_outgoing: false,
            ..saved
        };
        friend.normalize_owner(42);
        assert!(!friend.is_outgoing);
        assert_eq!(friend.sender_id, Some(99));
    }
}
