pub mod convert;
pub mod gateway;
pub mod runtime;
pub mod session;

pub use gateway::GrammersGateway;
pub use runtime::{AuthPrompt, ConnectedTelegram, TelegramConfig};
pub use session::{RusqliteSession, RusqliteSessionError};

#[cfg(test)]
mod tests {
    use crate::convert::{to_button_style, to_tl_entities};
    use crate::session::RusqliteSession;
    use grammers_session::Session;
    use grammers_session::types::{PeerAuth, PeerId, PeerInfo, UpdateState};
    use grammers_tl_types as tl;
    use xiks_types::{ButtonStyle, TextEntity, TextEntityKind};

    #[tokio::test]
    async fn rusqlite_session_persists_dc_peers_and_updates() {
        let sess = RusqliteSession::open_in_memory().unwrap();
        sess.set_home_dc_id(2).await.unwrap();
        assert_eq!(sess.home_dc_id().unwrap(), 2);

        sess.cache_peer(PeerInfo::User {
            id: 12345,
            auth: Some(PeerAuth::from_hash(999)),
            bot: Some(false),
            is_self: Some(true),
        })
        .await
        .unwrap();
        let self_peer = sess.peer(PeerId::self_user()).await.unwrap().unwrap();
        assert_eq!(self_peer.auth(), Some(PeerAuth::from_hash(999)));

        sess.set_update_state(UpdateState::Primary {
            pts: 42,
            date: 1000,
            seq: 7,
        })
        .await
        .unwrap();
        let state = sess.updates_state().await.unwrap();
        assert_eq!((state.pts, state.date, state.seq), (42, 1000, 7));
    }

    #[test]
    fn entity_and_button_style_conversion_preserves_custom_emoji_and_colors() {
        let tl_ents = to_tl_entities(&[
            TextEntity {
                offset: 0,
                length: 2,
                kind: TextEntityKind::CustomEmoji {
                    document_id: 777_888_999,
                },
            },
            TextEntity {
                offset: 3,
                length: 10,
                kind: TextEntityKind::Blockquote { collapsed: true },
            },
        ]);
        assert!(matches!(
            tl_ents[0],
            tl::enums::MessageEntity::CustomEmoji(tl::types::MessageEntityCustomEmoji {
                offset: 0,
                length: 2,
                document_id: 777_888_999,
            })
        ));
        assert!(matches!(
            tl_ents[1],
            tl::enums::MessageEntity::Blockquote(tl::types::MessageEntityBlockquote {
                collapsed: true,
                ..
            })
        ));

        let style = to_button_style(ButtonStyle::Primary, Some(12345));
        assert!(matches!(
            style,
            Some(tl::enums::KeyboardButtonStyle::Style(
                tl::types::KeyboardButtonStyle {
                    bg_primary: true,
                    bg_danger: false,
                    bg_success: false,
                    icon: Some(12345),
                }
            ))
        ));
    }
}
