use crate::ui::RichBuilder;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FrameStyle {
    #[default]
    RoundedBox,
    Blockquote,
    ExpandableCard,
    MinimalBar,
    Clean,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IconBadge {
    pub fallback: String,
    #[serde(default)]
    pub custom_emoji_id: Option<i64>,
}

impl IconBadge {
    pub fn emoji(fallback: impl Into<String>) -> Self {
        Self {
            fallback: fallback.into(),
            custom_emoji_id: None,
        }
    }

    pub fn custom(fallback: impl Into<String>, custom_emoji_id: i64) -> Self {
        Self {
            fallback: fallback.into(),
            custom_emoji_id: Some(custom_emoji_id),
        }
    }

    pub fn push_to(&self, builder: &mut RichBuilder) {
        if let Some(id) = self.custom_emoji_id {
            builder.custom_emoji(id, &self.fallback);
        } else {
            builder.text(&self.fallback);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IconPack {
    pub ok: IconBadge,
    pub err: IconBadge,
    pub warn: IconBadge,
    pub info: IconBadge,
    pub wait: IconBadge,
    pub config: IconBadge,
    pub module: IconBadge,
    pub command: IconBadge,
    pub lock: IconBadge,
    pub star: IconBadge,
    pub back: IconBadge,
    pub close: IconBadge,
    pub prev: IconBadge,
    pub next: IconBadge,
}

impl Default for IconPack {
    fn default() -> Self {
        Self {
            ok: IconBadge::emoji("✅"),
            err: IconBadge::emoji("❌"),
            warn: IconBadge::emoji("⚠️"),
            info: IconBadge::emoji("ℹ️"),
            wait: IconBadge::emoji("⏳"),
            config: IconBadge::emoji("⚙️"),
            module: IconBadge::emoji("🧩"),
            command: IconBadge::emoji("⚡"),
            lock: IconBadge::emoji("🔒"),
            star: IconBadge::emoji("✨"),
            back: IconBadge::emoji("◀️"),
            close: IconBadge::emoji("✖️"),
            prev: IconBadge::emoji("⬅️"),
            next: IconBadge::emoji("➡️"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeSpec {
    pub id: String,
    pub name: String,
    pub description: String,
    pub frame: FrameStyle,
    pub accent_bar: String,
    pub divider: String,
    pub bullet: String,
    pub icons: IconPack,
}

impl ThemeSpec {
    pub fn presets() -> Vec<ThemeSpec> {
        vec![
            Self::aurora(),
            Self::cyberpunk(),
            Self::minimal(),
            Self::hikka_classic(),
        ]
    }

    pub fn by_id(id: &str) -> Option<ThemeSpec> {
        Self::presets()
            .into_iter()
            .find(|t| t.id.eq_ignore_ascii_case(id))
    }

    pub fn aurora() -> Self {
        Self {
            id: "aurora".into(),
            name: "Aurora".into(),
            description: "Soft rounded headers, expandable blockquotes, clean hierarchy".into(),
            frame: FrameStyle::ExpandableCard,
            accent_bar: "▎".into(),
            divider: "──────────────────".into(),
            bullet: "•".into(),
            icons: IconPack::default(),
        }
    }

    pub fn cyberpunk() -> Self {
        Self {
            id: "cyberpunk".into(),
            name: "Cyberpunk".into(),
            description: "High-contrast box frame with neon terminal symbols".into(),
            frame: FrameStyle::RoundedBox,
            accent_bar: "┃".into(),
            divider: "━━━━━━━━━━━━━━━━━━".into(),
            bullet: "▸".into(),
            icons: IconPack {
                ok: IconBadge::emoji("🟢"),
                err: IconBadge::emoji("🔴"),
                warn: IconBadge::emoji("🟡"),
                info: IconBadge::emoji("💠"),
                wait: IconBadge::emoji("⏳"),
                config: IconBadge::emoji("🛠️"),
                module: IconBadge::emoji("📦"),
                command: IconBadge::emoji("⚡"),
                lock: IconBadge::emoji("🔐"),
                star: IconBadge::emoji("🌀"),
                ..IconPack::default()
            },
        }
    }

    pub fn minimal() -> Self {
        Self {
            id: "minimal".into(),
            name: "Minimal".into(),
            description: "Ultra-clean distraction-free typography".into(),
            frame: FrameStyle::MinimalBar,
            accent_bar: "│".into(),
            divider: "───".into(),
            bullet: "·".into(),
            icons: IconPack {
                ok: IconBadge::emoji("✓"),
                err: IconBadge::emoji("✕"),
                warn: IconBadge::emoji("!"),
                info: IconBadge::emoji("i"),
                wait: IconBadge::emoji("…"),
                config: IconBadge::emoji("⚙"),
                module: IconBadge::emoji("◇"),
                command: IconBadge::emoji("›"),
                lock: IconBadge::emoji("⚿"),
                star: IconBadge::emoji("★"),
                back: IconBadge::emoji("←"),
                close: IconBadge::emoji("✕"),
                prev: IconBadge::emoji("‹"),
                next: IconBadge::emoji("›"),
            },
        }
    }

    pub fn hikka_classic() -> Self {
        Self {
            id: "hikka".into(),
            name: "Hikka Classic".into(),
            description: "Familiar Hikka-inspired emoji badges and collapsible blocks".into(),
            frame: FrameStyle::Blockquote,
            accent_bar: "🎧".into(),
            divider: "〰〰〰〰〰〰〰〰〰".into(),
            bullet: "▫️".into(),
            icons: IconPack {
                ok: IconBadge::emoji("🦋"),
                err: IconBadge::emoji("🚫"),
                warn: IconBadge::emoji("🚧"),
                info: IconBadge::emoji("💎"),
                wait: IconBadge::emoji("⌛"),
                config: IconBadge::emoji("⚙️"),
                module: IconBadge::emoji("📦"),
                command: IconBadge::emoji("👉"),
                lock: IconBadge::emoji("🛡"),
                star: IconBadge::emoji("🌟"),
                ..IconPack::default()
            },
        }
    }
}

impl Default for ThemeSpec {
    fn default() -> Self {
        Self::aurora()
    }
}
