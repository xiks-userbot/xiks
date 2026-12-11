use grammers_client::message::{Button, InputMessage, Message, ReplyMarkup};
use grammers_client::peer::Peer;
use grammers_client::update::Article;
use grammers_session::types::{PeerId, PeerKind};
use grammers_tl_types as tl;
use xiks_core::{CompiledButton, CompiledButtonAction, CompiledInlineResult};
use xiks_types::{
    ButtonStyle, ChatKind, IncomingMessage, PeerInfo, RichText, SendOptions, TextEntity,
    TextEntityKind,
};

pub fn to_tl_entities(entities: &[TextEntity]) -> Vec<tl::enums::MessageEntity> {
    entities
        .iter()
        .map(|ent| {
            let offset = ent.offset;
            let length = ent.length;
            match &ent.kind {
                TextEntityKind::Bold => tl::types::MessageEntityBold { offset, length }.into(),
                TextEntityKind::Italic => tl::types::MessageEntityItalic { offset, length }.into(),
                TextEntityKind::Underline => {
                    tl::types::MessageEntityUnderline { offset, length }.into()
                }
                TextEntityKind::Strikethrough => {
                    tl::types::MessageEntityStrike { offset, length }.into()
                }
                TextEntityKind::Spoiler => {
                    tl::types::MessageEntitySpoiler { offset, length }.into()
                }
                TextEntityKind::Code => tl::types::MessageEntityCode { offset, length }.into(),
                TextEntityKind::Pre { language } => tl::types::MessageEntityPre {
                    offset,
                    length,
                    language: language.clone().unwrap_or_default(),
                }
                .into(),
                TextEntityKind::TextUrl { url } => tl::types::MessageEntityTextUrl {
                    offset,
                    length,
                    url: url.clone(),
                }
                .into(),
                TextEntityKind::MentionName { user_id } => tl::types::MessageEntityMentionName {
                    offset,
                    length,
                    user_id: *user_id,
                }
                .into(),
                TextEntityKind::CustomEmoji { document_id } => {
                    tl::types::MessageEntityCustomEmoji {
                        offset,
                        length,
                        document_id: *document_id,
                    }
                    .into()
                }
                TextEntityKind::Blockquote { collapsed } => tl::types::MessageEntityBlockquote {
                    offset,
                    length,
                    collapsed: *collapsed,
                }
                .into(),
            }
        })
        .collect()
}

pub fn to_button_style(
    style: ButtonStyle,
    emoji_id: Option<i64>,
) -> Option<tl::enums::KeyboardButtonStyle> {
    if style == ButtonStyle::Default && emoji_id.is_none() {
        return None;
    }
    Some(
        tl::types::KeyboardButtonStyle {
            bg_primary: style == ButtonStyle::Primary,
            bg_danger: style == ButtonStyle::Danger,
            bg_success: style == ButtonStyle::Success,
            icon: emoji_id,
        }
        .into(),
    )
}

pub fn to_grammers_button(btn: &CompiledButton) -> Button {
    let r#type = match &btn.action {
        CompiledButtonAction::CallbackData(data) => tl::types::InlineButtonTypeCallback {
            data: data.as_bytes().to_vec(),
            requires_password: false,
        }
        .into(),
        CompiledButtonAction::Url(url) => {
            tl::types::InlineButtonTypeUrl { url: url.clone() }.into()
        }
        CompiledButtonAction::SwitchInline {
            query,
            current_chat,
        } => tl::types::InlineButtonTypeSwitchInline {
            query: query.clone(),
            same_peer: *current_chat,
            peer_types: None,
        }
        .into(),
    };
    Button {
        raw: tl::types::KeyboardInlineButton {
            text: btn.text.clone(),
            r#type,
            style: to_button_style(btn.style, btn.emoji_id),
        }
        .into(),
    }
}

pub fn to_reply_markup(rows: &[Vec<CompiledButton>]) -> Option<ReplyMarkup> {
    if rows.is_empty() {
        return None;
    }
    let matrix: Vec<Vec<Button>> = rows
        .iter()
        .filter(|r| !r.is_empty())
        .map(|row| row.iter().map(to_grammers_button).collect())
        .collect();
    if matrix.is_empty() {
        None
    } else {
        Some(ReplyMarkup::from_buttons(&matrix))
    }
}

pub fn to_input_message(
    content: &RichText,
    opts: SendOptions,
    rows: Option<&[Vec<CompiledButton>]>,
) -> InputMessage {
    let safe = content.trimmed();
    let mut msg = InputMessage::new()
        .text(safe.text)
        .fmt_entities(to_tl_entities(&safe.entities))
        .link_preview(!opts.disable_preview)
        .silent(opts.silent)
        .reply_to(opts.reply_to);

    if let Some(markup) = rows.and_then(to_reply_markup) {
        msg = msg.reply_markup(markup);
    }
    msg
}

pub fn to_inline_article(item: &CompiledInlineResult) -> Article {
    let input = to_input_message(
        &item.content,
        SendOptions {
            disable_preview: true,
            ..Default::default()
        },
        Some(&item.rows),
    );
    let mut article = Article::new(&item.title, input).id(&item.id);
    if let Some(desc) = &item.description {
        article = article.description(desc);
    }
    if let Some(thumb) = &item.thumb_url {
        article = article.thumb_url(thumb);
    }
    article
}

pub fn peer_to_chat_kind(peer: Option<&Peer>, peer_id: PeerId) -> ChatKind {
    match peer {
        Some(Peer::User(u)) => {
            if u.is_bot() {
                ChatKind::Bot
            } else {
                ChatKind::Private
            }
        }
        Some(Peer::Group(_)) => match peer_id.kind() {
            PeerKind::Channel => ChatKind::Supergroup,
            _ => ChatKind::Group,
        },
        Some(Peer::Channel(_)) | Some(Peer::Community(_)) => ChatKind::Channel,
        None => match peer_id.kind() {
            PeerKind::User => ChatKind::Private,
            PeerKind::Chat => ChatKind::Group,
            PeerKind::Channel => ChatKind::Supergroup,
        },
    }
}

pub fn peer_to_info(peer: &Peer) -> PeerInfo {
    let id = peer.id().bot_api_dialog_id().unwrap_or(0);
    let kind = peer_to_chat_kind(Some(peer), peer.id());
    PeerInfo {
        id,
        kind,
        title: peer.name().unwrap_or("Unknown").to_string(),
        username: peer.username().map(str::to_string),
    }
}

pub fn to_xiks_message(msg: &Message, owner_id: i64) -> IncomingMessage {
    let peer_id = msg.peer_id();
    let chat_id = peer_id.bot_api_dialog_id().unwrap_or(0);
    let peer = msg.peer();
    let chat_kind = peer_to_chat_kind(peer, peer_id);
    let sender = msg.sender();
    let sender_id = msg.sender_id().and_then(|id| {
        if id == PeerId::self_user() {
            (owner_id != 0).then_some(owner_id)
        } else {
            id.bot_api_dialog_id()
        }
    });

    let mut out = IncomingMessage {
        chat_id,
        chat_kind,
        chat_title: peer.and_then(|p| p.name()).map(str::to_string),
        message_id: msg.id(),
        sender_id,
        sender_name: sender.and_then(|s| s.name()).map(str::to_string),
        sender_username: sender.and_then(|s| s.username()).map(str::to_string),
        is_outgoing: msg.outgoing(),
        text: msg.text().to_string(),
        reply_to_msg_id: msg.reply_to_message_id(),
        timestamp: msg.date().as_second(),
    };
    out.normalize_owner(owner_id);
    out
}

fn extract_update_msg_id(upd: &tl::enums::Update) -> Option<i32> {
    match upd {
        tl::enums::Update::MessageId(m) => Some(m.id),
        tl::enums::Update::NewMessage(m) => Some(m.message.id()),
        tl::enums::Update::NewChannelMessage(m) => Some(m.message.id()),
        _ => None,
    }
}

pub fn extract_sent_msg_id(updates: &tl::enums::Updates) -> Option<i32> {
    match updates {
        tl::enums::Updates::UpdateShortSentMessage(u) => Some(u.id),
        tl::enums::Updates::UpdateShortMessage(u) => Some(u.id),
        tl::enums::Updates::UpdateShortChatMessage(u) => Some(u.id),
        tl::enums::Updates::UpdateShort(u) => extract_update_msg_id(&u.update),
        tl::enums::Updates::Updates(u) => u.updates.iter().find_map(extract_update_msg_id),
        tl::enums::Updates::Combined(u) => u.updates.iter().find_map(extract_update_msg_id),
        _ => None,
    }
}
