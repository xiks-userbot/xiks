use grammers_session::types::{
    ChannelKind, ChannelState, DcOption, PeerAuth, PeerId, PeerInfo, PeerKind, UpdateState,
    UpdatesState,
};
use grammers_session::{BoxFuture, Session, SessionData};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::Mutex;

#[repr(u8)]
enum PeerSubtype {
    UserSelf = 1,
    UserBot = 2,
    UserSelfBot = 3,
    Megagroup = 4,
    Broadcast = 8,
    Gigagroup = 12,
    Community = 16,
}

#[derive(Debug)]
pub enum RusqliteSessionError {
    Poisoned,
    Sql(rusqlite::Error),
    AddrParse(std::net::AddrParseError),
    InvalidAuthKeyLength(usize),
}

impl std::error::Error for RusqliteSessionError {}

impl fmt::Display for RusqliteSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RusqliteSessionError::Poisoned => write!(f, "session lock is poisoned"),
            RusqliteSessionError::Sql(e) => write!(f, "sqlite error: {e}"),
            RusqliteSessionError::AddrParse(e) => write!(f, "invalid dc address: {e}"),
            RusqliteSessionError::InvalidAuthKeyLength(n) => {
                write!(f, "invalid auth key length {n}, expected 256")
            }
        }
    }
}

impl From<rusqlite::Error> for RusqliteSessionError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sql(value)
    }
}

impl From<std::net::AddrParseError> for RusqliteSessionError {
    fn from(value: std::net::AddrParseError) -> Self {
        Self::AddrParse(value)
    }
}

struct SessionCache {
    home_dc: i32,
    dc_options: HashMap<i32, DcOption>,
}

/// Persistent `grammers_session::Session` backed by `rusqlite` in WAL mode.
/// Avoids pulling `libsql` alongside `xiks-core`'s bundled SQLite build.
pub struct RusqliteSession {
    conn: Mutex<Connection>,
    cache: Mutex<SessionCache>,
}

impl RusqliteSession {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, RusqliteSessionError> {
        if let Some(parent) = path.as_ref().parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode = WAL;")?;
        Self::init_conn(conn)
    }

    pub fn open_in_memory() -> Result<Self, RusqliteSessionError> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn)
    }

    fn init_conn(conn: Connection) -> Result<Self, RusqliteSessionError> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS dc_home (
                dc_id INTEGER NOT NULL PRIMARY KEY
            );
            CREATE TABLE IF NOT EXISTS dc_option (
                dc_id INTEGER NOT NULL PRIMARY KEY,
                ipv4 TEXT NOT NULL,
                ipv6 TEXT NOT NULL,
                auth_key BLOB
            );
            CREATE TABLE IF NOT EXISTS peer_info (
                peer_id INTEGER NOT NULL PRIMARY KEY,
                hash INTEGER,
                subtype INTEGER
            );
            CREATE TABLE IF NOT EXISTS update_state (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                pts INTEGER NOT NULL,
                qts INTEGER NOT NULL,
                date INTEGER NOT NULL,
                seq INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS channel_state (
                channel_id INTEGER NOT NULL PRIMARY KEY,
                pts INTEGER NOT NULL
            );
            "#,
        )?;

        let defaults = SessionData::default();
        let home_dc = conn
            .query_row("SELECT dc_id FROM dc_home LIMIT 1", [], |row| {
                row.get::<_, i32>(0)
            })
            .optional()?
            .unwrap_or(defaults.home_dc);

        let mut dc_options = defaults.dc_options;
        {
            let mut stmt = conn.prepare("SELECT dc_id, ipv4, ipv6, auth_key FROM dc_option")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<Vec<u8>>>(3)?,
                ))
            })?;
            for row in rows {
                let (id, v4, v6, key_opt) = row?;
                let auth_key = match key_opt {
                    None => None,
                    Some(bytes) => {
                        let arr: [u8; 256] = bytes.try_into().map_err(|v: Vec<u8>| {
                            RusqliteSessionError::InvalidAuthKeyLength(v.len())
                        })?;
                        Some(arr)
                    }
                };
                dc_options.insert(
                    id,
                    DcOption {
                        id,
                        ipv4: v4.parse()?,
                        ipv6: v6.parse()?,
                        auth_key,
                    },
                );
            }
        }

        Ok(Self {
            conn: Mutex::new(conn),
            cache: Mutex::new(SessionCache {
                home_dc,
                dc_options,
            }),
        })
    }

    fn peer_sync(&self, peer: PeerId) -> Result<Option<PeerInfo>, RusqliteSessionError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| RusqliteSessionError::Poisoned)?;
        let row: Option<(i64, Option<i64>, Option<u8>)> =
            if let Some(pid) = peer.bot_api_dialog_id() {
                conn.query_row(
                    "SELECT peer_id, hash, subtype FROM peer_info WHERE peer_id = ?1 LIMIT 1",
                    params![pid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
            } else {
                conn.query_row(
                "SELECT peer_id, hash, subtype FROM peer_info WHERE (subtype & ?1) != 0 LIMIT 1",
                params![PeerSubtype::UserSelf as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            };

        let Some((raw_id, hash, subtype)) = row else {
            return Ok(None);
        };
        let Some(pid) = PeerId::from_bot_api_dialog_id(raw_id) else {
            return Ok(None);
        };
        let auth = hash.map(PeerAuth::from_hash);
        let bare = pid.bare_id_unchecked();

        Ok(Some(match pid.kind() {
            PeerKind::User => PeerInfo::User {
                id: bare,
                auth,
                bot: subtype.map(|s| (s & PeerSubtype::UserBot as u8) != 0),
                is_self: subtype.map(|s| (s & PeerSubtype::UserSelf as u8) != 0),
            },
            PeerKind::Chat => PeerInfo::Chat { id: bare },
            PeerKind::Channel => PeerInfo::Channel {
                id: bare,
                auth,
                kind: subtype.and_then(|s| match s {
                    x if x == PeerSubtype::Community as u8 => Some(ChannelKind::Community),
                    x if x == PeerSubtype::Gigagroup as u8 => Some(ChannelKind::Gigagroup),
                    x if x == PeerSubtype::Broadcast as u8 => Some(ChannelKind::Broadcast),
                    x if x == PeerSubtype::Megagroup as u8 => Some(ChannelKind::Megagroup),
                    _ => None,
                }),
            },
        }))
    }
}

impl Session for RusqliteSession {
    type Error = RusqliteSessionError;

    fn home_dc_id(&self) -> Result<i32, Self::Error> {
        Ok(self
            .cache
            .lock()
            .map_err(|_| RusqliteSessionError::Poisoned)?
            .home_dc)
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            self.cache
                .lock()
                .map_err(|_| RusqliteSessionError::Poisoned)?
                .home_dc = dc_id;
            let conn = self
                .conn
                .lock()
                .map_err(|_| RusqliteSessionError::Poisoned)?;
            conn.execute("DELETE FROM dc_home", [])?;
            conn.execute("INSERT INTO dc_home (dc_id) VALUES (?1)", params![dc_id])?;
            Ok(())
        })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, Self::Error> {
        Ok(self
            .cache
            .lock()
            .map_err(|_| RusqliteSessionError::Poisoned)?
            .dc_options
            .get(&dc_id)
            .cloned())
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), Self::Error>> {
        let opt = dc_option.clone();
        Box::pin(async move {
            self.cache
                .lock()
                .map_err(|_| RusqliteSessionError::Poisoned)?
                .dc_options
                .insert(opt.id, opt.clone());
            let conn = self
                .conn
                .lock()
                .map_err(|_| RusqliteSessionError::Poisoned)?;
            let key_slice = opt.auth_key.as_ref().map(|k| k.as_slice());
            conn.execute(
                "INSERT OR REPLACE INTO dc_option (dc_id, ipv4, ipv6, auth_key) VALUES (?1, ?2, ?3, ?4)",
                params![opt.id, opt.ipv4.to_string(), opt.ipv6.to_string(), key_slice],
            )?;
            Ok(())
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, Self::Error>> {
        Box::pin(async move { self.peer_sync(peer) })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            let merged = if let Some(mut existing) = self.peer_sync(peer.id())? {
                existing.extend_info(&peer);
                existing
            } else {
                peer
            };

            let subtype: Option<i64> = match &merged {
                PeerInfo::User { bot, is_self, .. } => {
                    match (bot.unwrap_or_default(), is_self.unwrap_or_default()) {
                        (true, true) => Some(PeerSubtype::UserSelfBot as i64),
                        (true, false) => Some(PeerSubtype::UserBot as i64),
                        (false, true) => Some(PeerSubtype::UserSelf as i64),
                        (false, false) => None,
                    }
                }
                PeerInfo::Chat { .. } => None,
                PeerInfo::Channel { kind, .. } => kind.map(|k| match k {
                    ChannelKind::Megagroup => PeerSubtype::Megagroup as i64,
                    ChannelKind::Broadcast => PeerSubtype::Broadcast as i64,
                    ChannelKind::Gigagroup => PeerSubtype::Gigagroup as i64,
                    ChannelKind::Community => PeerSubtype::Community as i64,
                }),
            };
            let peer_id = merged.id().bot_api_dialog_id_unchecked();
            let hash = merged.auth().map(|a| a.hash());

            let conn = self
                .conn
                .lock()
                .map_err(|_| RusqliteSessionError::Poisoned)?;
            conn.execute(
                "INSERT OR REPLACE INTO peer_info (peer_id, hash, subtype) VALUES (?1, ?2, ?3)",
                params![peer_id, hash, subtype],
            )?;
            Ok(())
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, Self::Error>> {
        Box::pin(async move {
            let conn = self
                .conn
                .lock()
                .map_err(|_| RusqliteSessionError::Poisoned)?;
            let mut state = conn
                .query_row(
                    "SELECT pts, qts, date, seq FROM update_state WHERE id = 1",
                    [],
                    |r| {
                        Ok(UpdatesState {
                            pts: r.get(0)?,
                            qts: r.get(1)?,
                            date: r.get(2)?,
                            seq: r.get(3)?,
                            channels: Vec::new(),
                        })
                    },
                )
                .optional()?
                .unwrap_or_default();

            let mut stmt = conn.prepare("SELECT channel_id, pts FROM channel_state")?;
            let channels = stmt
                .query_map([], |r| {
                    Ok(ChannelState {
                        id: r.get(0)?,
                        pts: r.get(1)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            state.channels = channels;
            Ok(state)
        })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            let mut conn = self
                .conn
                .lock()
                .map_err(|_| RusqliteSessionError::Poisoned)?;
            let tx = conn.transaction()?;
            match update {
                UpdateState::All(s) => {
                    tx.execute("DELETE FROM update_state", [])?;
                    tx.execute(
                        "INSERT INTO update_state (id, pts, qts, date, seq) VALUES (1, ?1, ?2, ?3, ?4)",
                        params![s.pts, s.qts, s.date, s.seq],
                    )?;
                    tx.execute("DELETE FROM channel_state", [])?;
                    for ch in s.channels {
                        tx.execute(
                            "INSERT OR REPLACE INTO channel_state (channel_id, pts) VALUES (?1, ?2)",
                            params![ch.id, ch.pts],
                        )?;
                    }
                }
                UpdateState::Primary { pts, date, seq } => {
                    let qts: i32 = tx
                        .query_row("SELECT qts FROM update_state WHERE id = 1", [], |r| {
                            r.get(0)
                        })
                        .optional()?
                        .unwrap_or(0);
                    tx.execute(
                        "INSERT OR REPLACE INTO update_state (id, pts, qts, date, seq) VALUES (1, ?1, ?2, ?3, ?4)",
                        params![pts, qts, date, seq],
                    )?;
                }
                UpdateState::Secondary { qts } => {
                    let (pts, date, seq): (i32, i32, i32) = tx
                        .query_row(
                            "SELECT pts, date, seq FROM update_state WHERE id = 1",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()?
                        .unwrap_or((0, 0, 0));
                    tx.execute(
                        "INSERT OR REPLACE INTO update_state (id, pts, qts, date, seq) VALUES (1, ?1, ?2, ?3, ?4)",
                        params![pts, qts, date, seq],
                    )?;
                }
                UpdateState::Channel { id, pts } => {
                    tx.execute(
                        "INSERT OR REPLACE INTO channel_state (channel_id, pts) VALUES (?1, ?2)",
                        params![id, pts],
                    )?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }
}
