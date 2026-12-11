use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use xiks_sdk::{Context, SdkError, SdkResult, XiksPlugin, export_plugin};
use xiks_types::{
    BuiltinAction, CallbackEvent, Capability, CapabilitySet, CommandInvocation, CommandSpec,
    ConfigField, ConfigSchema, ConfigValue, FormView, ListEntry, LocalizedText, ModuleManifest,
    ModuleSourceKind, PagedListView, RichBuilder, SecurityLevel, SecurityRule, UiButton, UiView,
    Validator,
};

const NOTES_STORAGE_KEY: &str = "notes_map";

#[derive(Default)]
pub struct NotesPlugin;

#[derive(Debug, Deserialize)]
struct CallbackPayload {
    id: String,
    payload: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NoteItem {
    title: String,
    body: String,
}

impl NotesPlugin {
    fn load_notes(ctx: &Context) -> SdkResult<BTreeMap<String, NoteItem>> {
        Ok(ctx.storage_get(NOTES_STORAGE_KEY)?.unwrap_or_default())
    }

    fn save_notes(ctx: &Context, notes: &BTreeMap<String, NoteItem>) -> SdkResult<()> {
        ctx.storage_set(NOTES_STORAGE_KEY, notes)
    }

    fn build_notes_list(ctx: &Context, page: u32) -> SdkResult<UiView> {
        let notes = Self::load_notes(ctx)?;
        let per_page = ctx
            .config("per_page")?
            .and_then(|v| v.as_i64())
            .unwrap_or(6)
            .clamp(1, 20) as u32;

        let items = notes
            .iter()
            .map(|(slug, note)| ListEntry {
                title: note.title.clone(),
                subtitle: Some(truncate(&note.body, 40)),
                badge: Some("📝".into()),
                button: Some(UiButton::callback(
                    format!("📝 {}", note.title),
                    "open_note",
                    slug.clone(),
                )),
            })
            .collect();

        Ok(UiView::PagedList(PagedListView {
            title: "Заметки (WASM)".into(),
            header: None,
            items,
            page,
            per_page,
            extra_rows: Vec::new(),
            columns: 2,
        }))
    }
}

impl XiksPlugin for NotesPlugin {
    fn manifest(&self) -> ModuleManifest {
        let mut m = ModuleManifest::new("example.notes", "Notes", "0.1.0");
        m.author = "Xiks Team".into();
        m.category = "utilities".into();
        m.source_kind = ModuleSourceKind::Wasm;
        m.icon = Some("📝".into());
        m.description = LocalizedText::new(
            "Interactive persistent notes running inside a sandboxed WASM plugin",
        )
        .with("ru", "Интерактивные заметки в изолированном WASM-плагине");
        m.capabilities = CapabilitySet::from_caps([
            Capability::Storage,
            Capability::InlineUi,
            Capability::TelegramSend,
            Capability::TelegramMutate,
        ]);
        let sudo_rule = SecurityRule {
            level: SecurityLevel::Sudo,
            ..Default::default()
        };
        m.commands = vec![
            CommandSpec::new(
                "note",
                LocalizedText::new("Save or view a note")
                    .with("ru", "Сохранить или открыть заметку"),
            )
            .with_usage("<name> [text]")
            .with_security(sudo_rule.clone()),
            CommandSpec::new(
                "notes",
                LocalizedText::new("Open interactive notes list")
                    .with("ru", "Открыть интерактивный список заметок"),
            )
            .with_security(sudo_rule.clone()),
            CommandSpec::new(
                "delnote",
                LocalizedText::new("Delete a note").with("ru", "Удалить заметку"),
            )
            .with_usage("<name>")
            .with_security(sudo_rule),
        ];
        m.config_schema = ConfigSchema::new(vec![
            ConfigField::new(
                "per_page",
                ConfigValue::Int(6),
                LocalizedText::new("Notes per page").with("ru", "Заметок на странице"),
            )
            .with_validator(Validator::Integer {
                min: Some(1),
                max: Some(20),
            }),
        ]);
        m
    }

    fn on_load(&self, ctx: &Context) -> SdkResult<()> {
        ctx.log_info("example-notes WASM plugin loaded");
        Ok(())
    }

    fn on_command(&self, ctx: &Context, inv: CommandInvocation) -> SdkResult<()> {
        match inv.command.as_str() {
            "notes" => {
                let view = Self::build_notes_list(ctx, 0)?;
                ctx.emit_view(&inv, &view)?;
            }
            "note" => {
                let Some(name) = inv.args.first().cloned() else {
                    ctx.answer_command_html(
                        &inv,
                        "<b>Использование:</b> <code>.note имя [текст]</code>",
                    )?;
                    return Ok(());
                };
                let slug = name.to_lowercase();
                let inline_body = inv
                    .raw_args
                    .strip_prefix(&name)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                let body = if inline_body.is_empty() {
                    inv.stdin_text().map(str::trim).unwrap_or("").to_string()
                } else {
                    inline_body
                };

                let mut notes = Self::load_notes(ctx)?;
                if body.is_empty() {
                    if let Some(existing) = notes.get(&slug) {
                        let mut rb = RichBuilder::new();
                        rb.bold(&existing.title).newline().text(&existing.body);
                        let view = UiView::Form(FormView {
                            title: format!("Заметка • {}", existing.title),
                            subtitle: None,
                            body: rb.build(),
                            rows: vec![vec![
                                UiButton::callback("🗑️ Удалить", "delete_note", slug),
                                UiButton::callback("📋 Все заметки", "list_notes", "0"),
                                UiButton::builtin("✖️", BuiltinAction::Close),
                            ]],
                            footer: None,
                        });
                        ctx.emit_view(&inv, &view)?;
                    } else {
                        ctx.answer_command_html(
                            &inv,
                            &format!("Заметка <code>{name}</code> не найдена."),
                        )?;
                    }
                } else {
                    notes.insert(
                        slug,
                        NoteItem {
                            title: name.clone(),
                            body,
                        },
                    );
                    Self::save_notes(ctx, &notes)?;
                    ctx.answer_command_html(&inv, &format!("✅ Заметка <b>{name}</b> сохранена."))?;
                }
            }
            "delnote" => {
                let Some(name) = inv.args.first() else {
                    ctx.answer_command_html(
                        &inv,
                        "<b>Использование:</b> <code>.delnote имя</code>",
                    )?;
                    return Ok(());
                };
                let mut notes = Self::load_notes(ctx)?;
                if notes.remove(&name.to_lowercase()).is_some() {
                    Self::save_notes(ctx, &notes)?;
                    ctx.answer_command_html(&inv, &format!("🗑️ Заметка <b>{name}</b> удалена."))?;
                } else {
                    ctx.answer_command_html(
                        &inv,
                        &format!("Заметка <code>{name}</code> не найдена."),
                    )?;
                }
            }
            other => return Err(SdkError::message(format!("unknown command: {other}"))),
        }
        Ok(())
    }

    fn on_callback(&self, ctx: &Context, cb: CallbackEvent) -> SdkResult<()> {
        let parsed: CallbackPayload = serde_json::from_str(&cb.payload)?;
        match parsed.id.as_str() {
            "open_note" => {
                let notes = Self::load_notes(ctx)?;
                if let Some(note) = notes.get(&parsed.payload) {
                    let mut rb = RichBuilder::new();
                    rb.text(&note.body);
                    let view = UiView::Form(FormView {
                        title: format!("📝 {}", note.title),
                        subtitle: None,
                        body: rb.build(),
                        rows: vec![vec![
                            UiButton::callback("🗑️ Удалить", "delete_note", parsed.payload),
                            UiButton::callback("◀️ К списку", "list_notes", "0"),
                            UiButton::builtin("✖️", BuiltinAction::Close),
                        ]],
                        footer: None,
                    });
                    ctx.edit_view(&cb.session_id, &view)?;
                    ctx.answer_callback(&cb.callback_id, None, false)?;
                } else {
                    ctx.answer_callback(&cb.callback_id, Some("Заметка уже удалена"), true)?;
                }
            }
            "delete_note" => {
                let mut notes = Self::load_notes(ctx)?;
                notes.remove(&parsed.payload);
                Self::save_notes(ctx, &notes)?;
                let view = Self::build_notes_list(ctx, 0)?;
                ctx.edit_view(&cb.session_id, &view)?;
                ctx.answer_callback(&cb.callback_id, Some("Удалено"), false)?;
            }
            "list_notes" => {
                let page = parsed.payload.parse::<u32>().unwrap_or(0);
                let view = Self::build_notes_list(ctx, page)?;
                ctx.edit_view(&cb.session_id, &view)?;
                ctx.answer_callback(&cb.callback_id, None, false)?;
            }
            _ => {}
        }
        Ok(())
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

export_plugin!(NotesPlugin);
