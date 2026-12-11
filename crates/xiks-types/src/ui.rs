use serde::{Deserialize, Serialize};

/// Telegram MTProto UTF-16 code-unit entity kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TextEntityKind {
    Bold,
    Italic,
    Underline,
    Strikethrough,
    Spoiler,
    Code,
    Pre {
        #[serde(default)]
        language: Option<String>,
    },
    TextUrl {
        url: String,
    },
    MentionName {
        user_id: i64,
    },
    CustomEmoji {
        document_id: i64,
    },
    Blockquote {
        #[serde(default)]
        collapsed: bool,
    },
}

/// Entity span measured in UTF-16 code units, matching Telegram's MTProto specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEntity {
    pub offset: i32,
    pub length: i32,
    pub kind: TextEntityKind,
}

/// Pre-compiled Telegram rich message (plain UTF-8 text + UTF-16 entity offsets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RichText {
    pub text: String,
    #[serde(default)]
    pub entities: Vec<TextEntity>,
}

impl RichText {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            entities: Vec::new(),
        }
    }

    pub fn from_html(html: &str) -> Self {
        parse_telegram_html(html)
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn utf16_len(&self) -> i32 {
        utf16_len(&self.text)
    }

    /// Return a Telegram-safe copy with leading/trailing whitespace trimmed and all entity
    /// UTF-16 bounds clamped to valid character boundaries and non-overlapping rules.
    pub fn trimmed(&self) -> Self {
        let trimmed = self.text.trim();
        if trimmed.is_empty() {
            return Self::default();
        }
        let start_trim_bytes = self.text.len() - self.text.trim_start().len();
        let lead_u16 = utf16_len(&self.text[..start_trim_bytes]);
        let max_u16 = utf16_len(trimmed);

        let mut valid_boundary = vec![false; (max_u16 as usize) + 1];
        valid_boundary[0] = true;
        let mut cursor = 0usize;
        for ch in trimmed.chars() {
            cursor += ch.len_utf16();
            valid_boundary[cursor] = true;
        }

        let mut normalized = Vec::with_capacity(self.entities.len());
        for ent in &self.entities {
            if ent.length <= 0 {
                continue;
            }
            let raw_start = ent.offset;
            let raw_end = ent.offset.saturating_add(ent.length);
            let mut start = (raw_start.max(lead_u16) - lead_u16).clamp(0, max_u16);
            let mut end = (raw_end.min(lead_u16 + max_u16) - lead_u16).clamp(0, max_u16);

            while (start as usize) < valid_boundary.len() && !valid_boundary[start as usize] {
                start += 1;
            }
            while end > start && !valid_boundary[end as usize] {
                end -= 1;
            }

            if end > start {
                normalized.push(TextEntity {
                    offset: start,
                    length: end - start,
                    kind: ent.kind.clone(),
                });
            }
        }

        normalized.sort_by_key(|e| (e.offset, std::cmp::Reverse(e.length)));

        // Telegram forbids nested/co-located entities inside Code and Pre spans.
        let monospace_spans: Vec<(i32, i32)> = normalized
            .iter()
            .filter(|e| matches!(e.kind, TextEntityKind::Code | TextEntityKind::Pre { .. }))
            .map(|e| (e.offset, e.offset + e.length))
            .collect();

        let filtered = normalized
            .into_iter()
            .filter(|e| {
                if matches!(e.kind, TextEntityKind::Code | TextEntityKind::Pre { .. }) {
                    return true;
                }
                let e_start = e.offset;
                let e_end = e.offset + e.length;
                !monospace_spans
                    .iter()
                    .any(|&(ms, me)| e_start >= ms && e_end <= me)
            })
            .collect();

        Self {
            text: trimmed.to_string(),
            entities: filtered,
        }
    }
}

impl From<&str> for RichText {
    fn from(value: &str) -> Self {
        Self::plain(value)
    }
}

impl From<String> for RichText {
    fn from(value: String) -> Self {
        Self::plain(value)
    }
}

#[inline]
pub fn utf16_len(s: &str) -> i32 {
    s.encode_utf16().count() as i32
}

/// Fluent builder for constructing Telegram `RichText` with exact UTF-16 entity offsets.
#[derive(Debug, Default, Clone)]
pub struct RichBuilder {
    text: String,
    entities: Vec<TextEntity>,
    utf16_cursor: i32,
}

impl RichBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&mut self, s: &str) -> &mut Self {
        self.text.push_str(s);
        self.utf16_cursor += utf16_len(s);
        self
    }

    pub fn newline(&mut self) -> &mut Self {
        self.text("\n")
    }

    pub fn line(&mut self, s: &str) -> &mut Self {
        self.text(s).newline()
    }

    pub fn span(&mut self, s: &str, kind: TextEntityKind) -> &mut Self {
        let len = utf16_len(s);
        if len > 0 {
            self.entities.push(TextEntity {
                offset: self.utf16_cursor,
                length: len,
                kind,
            });
            self.text.push_str(s);
            self.utf16_cursor += len;
        }
        self
    }

    pub fn bold(&mut self, s: &str) -> &mut Self {
        self.span(s, TextEntityKind::Bold)
    }

    pub fn italic(&mut self, s: &str) -> &mut Self {
        self.span(s, TextEntityKind::Italic)
    }

    pub fn underline(&mut self, s: &str) -> &mut Self {
        self.span(s, TextEntityKind::Underline)
    }

    pub fn strike(&mut self, s: &str) -> &mut Self {
        self.span(s, TextEntityKind::Strikethrough)
    }

    pub fn spoiler(&mut self, s: &str) -> &mut Self {
        self.span(s, TextEntityKind::Spoiler)
    }

    pub fn code(&mut self, s: &str) -> &mut Self {
        self.span(s, TextEntityKind::Code)
    }

    pub fn pre(&mut self, s: &str, language: Option<&str>) -> &mut Self {
        self.span(
            s,
            TextEntityKind::Pre {
                language: language.map(str::to_string),
            },
        )
    }

    pub fn link(&mut self, label: &str, url: &str) -> &mut Self {
        self.span(
            label,
            TextEntityKind::TextUrl {
                url: url.to_string(),
            },
        )
    }

    pub fn mention(&mut self, label: &str, user_id: i64) -> &mut Self {
        self.span(label, TextEntityKind::MentionName { user_id })
    }

    pub fn custom_emoji(&mut self, document_id: i64, fallback: &str) -> &mut Self {
        self.span(fallback, TextEntityKind::CustomEmoji { document_id })
    }

    /// Wrap anything appended inside `f` with a Telegram entity (supports nested styling).
    pub fn wrap(&mut self, kind: TextEntityKind, f: impl FnOnce(&mut Self)) -> &mut Self {
        let start = self.utf16_cursor;
        f(self);
        let len = self.utf16_cursor - start;
        if len > 0 {
            self.entities.push(TextEntity {
                offset: start,
                length: len,
                kind,
            });
        }
        self
    }

    pub fn blockquote(&mut self, collapsed: bool, f: impl FnOnce(&mut Self)) -> &mut Self {
        self.wrap(TextEntityKind::Blockquote { collapsed }, f)
    }

    pub fn append_rich(&mut self, rich: &RichText) -> &mut Self {
        let base = self.utf16_cursor;
        let max_u16 = utf16_len(&rich.text);
        self.text.push_str(&rich.text);
        self.utf16_cursor += max_u16;
        for ent in &rich.entities {
            if ent.length <= 0 {
                continue;
            }
            let start = ent.offset.clamp(0, max_u16);
            let end = ent.offset.saturating_add(ent.length).clamp(0, max_u16);
            if end > start {
                self.entities.push(TextEntity {
                    offset: base + start,
                    length: end - start,
                    kind: ent.kind.clone(),
                });
            }
        }
        self
    }

    pub fn kv(&mut self, key: &str, value: &str) -> &mut Self {
        self.bold(key).text(": ").code(value).newline()
    }

    pub fn build(&self) -> RichText {
        RichText {
            text: self.text.clone(),
            entities: self.entities.clone(),
        }
    }

    pub fn into_rich_text(self) -> RichText {
        RichText {
            text: self.text,
            entities: self.entities,
        }
    }
}

pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Parse Telegram HTML subset into `RichText` with exact UTF-16 entity spans.
pub fn parse_telegram_html(html: &str) -> RichText {
    struct OpenTag {
        name: String,
        start_utf16: i32,
        kind: Option<TextEntityKind>,
    }

    let mut builder = RichBuilder::new();
    let mut stack: Vec<OpenTag> = Vec::new();
    let mut idx = 0;
    let bytes = html.as_bytes();

    while idx < bytes.len() {
        if bytes[idx] == b'<'
            && let Some(rel_end) = html[idx + 1..].find('>')
        {
            let raw_tag = html[idx + 1..idx + 1 + rel_end].trim();
            idx += rel_end + 2;

            if let Some(closing) = raw_tag.strip_prefix('/') {
                let tag_name = closing.trim().to_ascii_lowercase();
                if let Some(pos) = stack.iter().rposition(|t| t.name == tag_name) {
                    let open = stack.remove(pos);
                    let len = builder.utf16_cursor - open.start_utf16;
                    if len > 0
                        && let Some(kind) = open.kind
                    {
                        builder.entities.push(TextEntity {
                            offset: open.start_utf16,
                            length: len,
                            kind,
                        });
                    }
                }
                continue;
            }

            let self_closing = raw_tag.ends_with('/');
            let tag_body = raw_tag.trim_end_matches('/').trim();
            let (tag_name, attrs) = split_tag_and_attrs(tag_body);
            if tag_name == "br" {
                builder.newline();
                continue;
            }

            let kind = resolve_html_tag(&tag_name, attrs);
            if !self_closing {
                stack.push(OpenTag {
                    name: tag_name,
                    start_utf16: builder.utf16_cursor,
                    kind,
                });
            }
            continue;
        }

        if bytes[idx] == b'&'
            && let Some((decoded, consumed)) = decode_html_entity(&html[idx..])
        {
            builder.text(&decoded);
            idx += consumed;
            continue;
        }

        // Advance up to the next '<' or '&' (respecting UTF-8 char boundaries).
        let rest = &html[idx..];
        let first_len = rest.chars().next().map(char::len_utf8).unwrap_or(1);
        let next_special = rest[first_len..]
            .find(['<', '&'])
            .map(|p| p + first_len)
            .unwrap_or(rest.len());
        builder.text(&rest[..next_special]);
        idx += next_special;
    }

    builder.build()
}

fn split_tag_and_attrs(tag_body: &str) -> (String, &str) {
    if let Some(pos) = tag_body.find(char::is_whitespace) {
        (tag_body[..pos].to_ascii_lowercase(), tag_body[pos..].trim())
    } else {
        (tag_body.to_ascii_lowercase(), "")
    }
}

fn extract_attr(attrs: &str, name: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let needle = format!("{name}=");
    let pos = lower.find(&needle)?;
    let after = attrs[pos + needle.len()..].trim_start();
    if let Some(stripped) = after.strip_prefix('"') {
        let end = stripped.find('"')?;
        Some(stripped[..end].to_string())
    } else if let Some(stripped) = after.strip_prefix('\'') {
        let end = stripped.find('\'')?;
        Some(stripped[..end].to_string())
    } else {
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        Some(after[..end].to_string())
    }
}

fn has_flag_attr(attrs: &str, flag: &str) -> bool {
    attrs.split_whitespace().any(|tok| {
        tok.eq_ignore_ascii_case(flag) || tok.to_ascii_lowercase().starts_with(&format!("{flag}="))
    })
}

fn resolve_html_tag(tag: &str, attrs: &str) -> Option<TextEntityKind> {
    match tag {
        "b" | "strong" => Some(TextEntityKind::Bold),
        "i" | "em" => Some(TextEntityKind::Italic),
        "u" | "ins" => Some(TextEntityKind::Underline),
        "s" | "strike" | "del" => Some(TextEntityKind::Strikethrough),
        "tg-spoiler" => Some(TextEntityKind::Spoiler),
        "span" => {
            let class = extract_attr(attrs, "class")?;
            if class.split_whitespace().any(|c| c == "tg-spoiler") {
                Some(TextEntityKind::Spoiler)
            } else {
                None
            }
        }
        "code" => {
            let lang = extract_attr(attrs, "class")
                .and_then(|c| c.strip_prefix("language-").map(str::to_string));
            if let Some(language) = lang {
                Some(TextEntityKind::Pre {
                    language: Some(language),
                })
            } else {
                Some(TextEntityKind::Code)
            }
        }
        "pre" => {
            let language = extract_attr(attrs, "language");
            Some(TextEntityKind::Pre { language })
        }
        "a" => {
            let href = extract_attr(attrs, "href")?;
            if let Some(id_str) = href.strip_prefix("tg://user?id=")
                && let Ok(user_id) = id_str.parse::<i64>()
            {
                return Some(TextEntityKind::MentionName { user_id });
            }
            Some(TextEntityKind::TextUrl { url: href })
        }
        "tg-emoji" => {
            let id = extract_attr(attrs, "emoji-id")?.parse::<i64>().ok()?;
            Some(TextEntityKind::CustomEmoji { document_id: id })
        }
        "blockquote" => Some(TextEntityKind::Blockquote {
            collapsed: has_flag_attr(attrs, "expandable"),
        }),
        _ => None,
    }
}

fn decode_html_entity(input: &str) -> Option<(String, usize)> {
    let semi = input.find(';')?;
    if semi > 12 {
        return None;
    }
    let entity = &input[1..semi];
    let decoded = match entity {
        "lt" => "<".to_string(),
        "gt" => ">".to_string(),
        "amp" => "&".to_string(),
        "quot" => "\"".to_string(),
        "apos" | "#39" => "'".to_string(),
        "nbsp" => "\u{00A0}".to_string(),
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            let cp = u32::from_str_radix(&entity[2..], 16).ok()?;
            char::from_u32(cp)?.to_string()
        }
        _ if entity.starts_with('#') => {
            let cp = entity[1..].parse::<u32>().ok()?;
            char::from_u32(cp)?.to_string()
        }
        _ => return None,
    };
    Some((decoded, semi + 1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UiOutputMode {
    /// Use companion inline bot if available, otherwise fall back to styled text.
    #[default]
    Auto,
    /// Force plain/styled text output even when the companion inline bot is connected (`--simple`).
    SimpleText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ButtonStyle {
    #[default]
    Default,
    Primary,
    Success,
    Danger,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BuiltinAction {
    Close,
    Back,
    Refresh,
    Page {
        page: u32,
    },
    OpenHelp {
        #[serde(default)]
        module_id: Option<String>,
        #[serde(default)]
        page: u32,
    },
    OpenConfig {
        #[serde(default)]
        module_id: Option<String>,
        #[serde(default)]
        key: Option<String>,
        #[serde(default)]
        page: u32,
    },
    ToggleConfig {
        module_id: String,
        key: String,
    },
    StepConfig {
        module_id: String,
        key: String,
        delta: f64,
    },
    SelectChoice {
        module_id: String,
        key: String,
        index: usize,
    },
    PromptConfig {
        module_id: String,
        key: String,
    },
    ResetConfig {
        module_id: String,
        key: String,
    },
    SetTheme {
        theme_id: String,
    },
    ToggleModule {
        module_id: String,
    },
    UnloadModule {
        module_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiButtonAction {
    Callback {
        id: String,
        #[serde(default)]
        payload: String,
    },
    Url {
        url: String,
    },
    SwitchInline {
        query: String,
        #[serde(default)]
        current_chat: bool,
    },
    Builtin(BuiltinAction),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiButton {
    pub text: String,
    #[serde(default)]
    pub emoji_id: Option<i64>,
    #[serde(default)]
    pub style: ButtonStyle,
    pub action: UiButtonAction,
}

impl UiButton {
    pub fn callback(
        text: impl Into<String>,
        id: impl Into<String>,
        payload: impl Into<String>,
    ) -> Self {
        Self {
            text: text.into(),
            emoji_id: None,
            style: ButtonStyle::Default,
            action: UiButtonAction::Callback {
                id: id.into(),
                payload: payload.into(),
            },
        }
    }

    pub fn url(text: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            emoji_id: None,
            style: ButtonStyle::Default,
            action: UiButtonAction::Url { url: url.into() },
        }
    }

    pub fn builtin(text: impl Into<String>, action: BuiltinAction) -> Self {
        Self {
            text: text.into(),
            emoji_id: None,
            style: ButtonStyle::Default,
            action: UiButtonAction::Builtin(action),
        }
    }

    pub fn with_emoji(mut self, emoji_id: i64) -> Self {
        self.emoji_id = Some(emoji_id);
        self
    }

    pub fn with_style(mut self, style: ButtonStyle) -> Self {
        self.style = style;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormView {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    pub body: RichText,
    #[serde(default)]
    pub rows: Vec<Vec<UiButton>>,
    #[serde(default)]
    pub footer: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListEntry {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub badge: Option<String>,
    #[serde(default)]
    pub button: Option<UiButton>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PagedListView {
    pub title: String,
    #[serde(default)]
    pub header: Option<RichText>,
    pub items: Vec<ListEntry>,
    #[serde(default)]
    pub page: u32,
    #[serde(default = "default_per_page")]
    pub per_page: u32,
    #[serde(default)]
    pub extra_rows: Vec<Vec<UiButton>>,
    #[serde(default)]
    pub columns: u8,
}

fn default_per_page() -> u32 {
    8
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CardField {
    pub label: String,
    pub value: String,
    #[serde(default)]
    pub code: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CardView {
    pub title: String,
    #[serde(default)]
    pub status: CardStatus,
    #[serde(default)]
    pub description: Option<RichText>,
    #[serde(default)]
    pub fields: Vec<CardField>,
    #[serde(default)]
    pub collapsible_details: Option<RichText>,
    #[serde(default)]
    pub rows: Vec<Vec<UiButton>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CardStatus {
    #[default]
    Info,
    Success,
    Warning,
    Error,
    Loading,
    Config,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GallerySlide {
    pub media_url: String,
    #[serde(default)]
    pub caption: RichText,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GalleryView {
    pub title: String,
    pub slides: Vec<GallerySlide>,
    #[serde(default)]
    pub index: usize,
    #[serde(default)]
    pub extra_rows: Vec<Vec<UiButton>>,
}

/// High-level declarative UI component rendered through `ThemeRenderer` and `UiSessionManager`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "view", rename_all = "snake_case")]
pub enum UiView {
    Form(FormView),
    PagedList(PagedListView),
    Card(CardView),
    Gallery(GalleryView),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InlineResultItem {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub thumb_url: Option<String>,
    pub content: RichText,
    #[serde(default)]
    pub rows: Vec<Vec<UiButton>>,
}
