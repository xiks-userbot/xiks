use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A localized string supporting a default fallback and language-specific variants
/// (compatible with Hikka's `strings` / `strings_ru` / `@loader.command(ru_doc=...)`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LocalizedText {
    pub default: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub translations: BTreeMap<String, String>,
}

impl LocalizedText {
    pub fn new(default: impl Into<String>) -> Self {
        Self {
            default: default.into(),
            translations: BTreeMap::new(),
        }
    }

    pub fn with(mut self, lang: impl Into<String>, text: impl Into<String>) -> Self {
        self.translations
            .insert(lang.into().to_lowercase(), text.into());
        self
    }

    /// Resolve text for the requested language (`"ru"`, `"en"`, etc.), falling back
    /// to base language (`"ru-RU"` -> `"ru"`) and then `default`.
    pub fn resolve(&self, lang: &str) -> &str {
        let normalized = lang.trim().to_lowercase();
        if let Some(exact) = self.translations.get(&normalized) {
            return exact;
        }
        if let Some((base, _)) = normalized.split_once(['-', '_'])
            && let Some(matched) = self.translations.get(base)
        {
            return matched;
        }
        if !self.default.is_empty() {
            return &self.default;
        }
        self.translations
            .values()
            .next()
            .map(String::as_str)
            .unwrap_or("")
    }
}

impl From<&str> for LocalizedText {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for LocalizedText {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}
