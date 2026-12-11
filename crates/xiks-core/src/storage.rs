use crate::error::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use xiks_types::{Capability, CapabilitySet, ModuleSourceKind, SecurityLevel};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleRecord {
    pub module_id: String,
    pub source_kind: ModuleSourceKind,
    pub location: String,
    pub enabled: bool,
    pub granted_caps: CapabilitySet,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct KvEntryRecord {
    pub module_id: String,
    pub key: String,
    pub value_json: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigEntryRecord {
    pub module_id: String,
    pub key: String,
    pub value_json: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreSettingRecord {
    pub key: String,
    pub value_json: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SecurityUserRecord {
    pub user_id: i64,
    pub level: SecurityLevel,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TargetedRuleRecord {
    pub scope_key: String,
    pub level: SecurityLevel,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StorageSnapshot {
    #[serde(default)]
    pub core_settings: Vec<CoreSettingRecord>,
    #[serde(default)]
    pub module_configs: Vec<ConfigEntryRecord>,
    #[serde(default)]
    pub kv_store: Vec<KvEntryRecord>,
    #[serde(default)]
    pub security_users: Vec<SecurityUserRecord>,
    #[serde(default)]
    pub targeted_rules: Vec<TargetedRuleRecord>,
    #[serde(default)]
    pub installed_modules: Vec<ModuleRecord>,
}

#[derive(Debug, Clone, Default)]
pub struct RestoreParts {
    pub core_settings: bool,
    pub module_configs: bool,
    pub kv_store: bool,
    pub security: bool,
    pub installed_modules: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreStats {
    pub core_settings: usize,
    pub module_configs: usize,
    pub kv_entries: usize,
    pub security_users: usize,
    pub targeted_rules: usize,
    pub modules: usize,
}

/// Thread-safe SQLite persistence layer for module KV data, configs, security rules, and registry.
#[derive(Clone)]
pub struct Storage {
    conn: Arc<Mutex<Connection>>,
}

impl Storage {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        if let Some(parent) = path.as_ref().parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
        let storage = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        storage.migrate()?;
        Ok(storage)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let storage = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        storage.migrate()?;
        Ok(storage)
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS kv_store (
                module_id TEXT NOT NULL,
                key TEXT NOT NULL,
                value_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (module_id, key)
            );
            CREATE TABLE IF NOT EXISTS module_configs (
                module_id TEXT NOT NULL,
                key TEXT NOT NULL,
                value_json TEXT NOT NULL,
                PRIMARY KEY (module_id, key)
            );
            CREATE TABLE IF NOT EXISTS core_settings (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS security_users (
                user_id INTEGER PRIMARY KEY,
                level TEXT NOT NULL,
                note TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE IF NOT EXISTS targeted_rules (
                scope_key TEXT PRIMARY KEY,
                level TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS installed_modules (
                module_id TEXT PRIMARY KEY,
                source_kind TEXT NOT NULL,
                location TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                granted_caps_json TEXT NOT NULL
            );
            "#,
        )?;
        Ok(())
    }

    pub fn kv_get_raw(&self, module_id: &str, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let val = conn
            .query_row(
                "SELECT value_json FROM kv_store WHERE module_id = ?1 AND key = ?2",
                params![module_id, key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(val)
    }

    pub fn kv_set_raw(&self, module_id: &str, key: &str, value_json: &str) -> Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute(
            r#"
            INSERT INTO kv_store (module_id, key, value_json, updated_at)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(module_id, key) DO UPDATE SET
                value_json = excluded.value_json,
                updated_at = excluded.updated_at
            "#,
            params![module_id, key, value_json, now],
        )?;
        Ok(())
    }

    pub fn kv_get<T: DeserializeOwned>(&self, module_id: &str, key: &str) -> Result<Option<T>> {
        match self.kv_get_raw(module_id, key)? {
            Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            None => Ok(None),
        }
    }

    pub fn kv_set<T: Serialize>(&self, module_id: &str, key: &str, value: &T) -> Result<()> {
        let json = serde_json::to_string(value)?;
        self.kv_set_raw(module_id, key, &json)
    }

    pub fn kv_delete(&self, module_id: &str, key: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let rows = conn.execute(
            "DELETE FROM kv_store WHERE module_id = ?1 AND key = ?2",
            params![module_id, key],
        )?;
        Ok(rows > 0)
    }

    pub fn kv_keys(&self, module_id: &str, prefix: Option<&str>) -> Result<Vec<String>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT key FROM kv_store WHERE module_id = ?1 AND (?2 IS NULL OR key LIKE ?2 || '%') ORDER BY key",
        )?;
        let rows = stmt
            .query_map(params![module_id, prefix], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn config_get_raw(&self, module_id: &str, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let val = conn
            .query_row(
                "SELECT value_json FROM module_configs WHERE module_id = ?1 AND key = ?2",
                params![module_id, key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(val)
    }

    pub fn config_set_raw(&self, module_id: &str, key: &str, value_json: &str) -> Result<()> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute(
            r#"
            INSERT INTO module_configs (module_id, key, value_json)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(module_id, key) DO UPDATE SET value_json = excluded.value_json
            "#,
            params![module_id, key, value_json],
        )?;
        Ok(())
    }

    pub fn config_delete(&self, module_id: &str, key: &str) -> Result<()> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute(
            "DELETE FROM module_configs WHERE module_id = ?1 AND key = ?2",
            params![module_id, key],
        )?;
        Ok(())
    }

    pub fn core_get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM core_settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|s| serde_json::from_str(&s).map_err(Into::into))
            .transpose()
    }

    pub fn core_set<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        let json = serde_json::to_string(value)?;
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute(
            r#"
            INSERT INTO core_settings (key, value_json)
            VALUES (?1, ?2)
            ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json
            "#,
            params![key, json],
        )?;
        Ok(())
    }

    pub fn set_user_level(&self, user_id: i64, level: SecurityLevel, note: &str) -> Result<()> {
        let level_json = serde_json::to_string(&level)?;
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute(
            r#"
            INSERT INTO security_users (user_id, level, note)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(user_id) DO UPDATE SET level = excluded.level, note = excluded.note
            "#,
            params![user_id, level_json, note],
        )?;
        Ok(())
    }

    pub fn remove_user_level(&self, user_id: i64) -> Result<bool> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let rows = conn.execute(
            "DELETE FROM security_users WHERE user_id = ?1",
            params![user_id],
        )?;
        Ok(rows > 0)
    }

    pub fn user_level(&self, user_id: i64) -> Result<Option<SecurityLevel>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT level FROM security_users WHERE user_id = ?1",
                params![user_id],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|s| serde_json::from_str(&s).map_err(Into::into))
            .transpose()
    }

    pub fn list_security_users(&self) -> Result<Vec<(i64, SecurityLevel, String)>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT user_id, level, note FROM security_users ORDER BY user_id")?;
        let mut out = Vec::new();
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for item in rows {
            let (id, raw_lvl, note) = item?;
            let level: SecurityLevel = serde_json::from_str(&raw_lvl)?;
            out.push((id, level, note));
        }
        Ok(out)
    }

    pub fn set_targeted_rule(&self, scope_key: &str, level: SecurityLevel) -> Result<()> {
        let level_json = serde_json::to_string(&level)?;
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute(
            r#"
            INSERT INTO targeted_rules (scope_key, level)
            VALUES (?1, ?2)
            ON CONFLICT(scope_key) DO UPDATE SET level = excluded.level
            "#,
            params![scope_key, level_json],
        )?;
        Ok(())
    }

    pub fn delete_targeted_rule(&self, scope_key: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let rows = conn.execute(
            "DELETE FROM targeted_rules WHERE scope_key = ?1",
            params![scope_key],
        )?;
        Ok(rows > 0)
    }

    pub fn targeted_rule(&self, scope_key: &str) -> Result<Option<SecurityLevel>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT level FROM targeted_rules WHERE scope_key = ?1",
                params![scope_key],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|s| serde_json::from_str(&s).map_err(Into::into))
            .transpose()
    }

    pub fn list_targeted_rules(&self) -> Result<Vec<(String, SecurityLevel)>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT scope_key, level FROM targeted_rules ORDER BY scope_key")?;
        let mut out = Vec::new();
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for item in rows {
            let (scope, raw_lvl) = item?;
            out.push((scope, serde_json::from_str(&raw_lvl)?));
        }
        Ok(out)
    }

    pub fn upsert_module_record(&self, rec: &ModuleRecord) -> Result<()> {
        let kind_json = serde_json::to_string(&rec.source_kind)?;
        let caps_vec: Vec<Capability> = rec.granted_caps.0.iter().copied().collect();
        let caps_json = serde_json::to_string(&caps_vec)?;
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute(
            r#"
            INSERT INTO installed_modules (module_id, source_kind, location, enabled, granted_caps_json)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(module_id) DO UPDATE SET
                source_kind = excluded.source_kind,
                location = excluded.location,
                enabled = excluded.enabled,
                granted_caps_json = excluded.granted_caps_json
            "#,
            params![
                rec.module_id,
                kind_json,
                rec.location,
                i32::from(rec.enabled),
                caps_json
            ],
        )?;
        Ok(())
    }

    pub fn list_module_records(&self) -> Result<Vec<ModuleRecord>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT module_id, source_kind, location, enabled, granted_caps_json FROM installed_modules ORDER BY module_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i32>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (module_id, kind_raw, location, enabled, caps_raw) = item?;
            let source_kind: ModuleSourceKind = serde_json::from_str(&kind_raw)?;
            let caps: Vec<Capability> = serde_json::from_str(&caps_raw)?;
            out.push(ModuleRecord {
                module_id,
                source_kind,
                location,
                enabled: enabled != 0,
                granted_caps: CapabilitySet::from_caps(caps),
            });
        }
        Ok(out)
    }

    pub fn delete_module_record(&self, module_id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let rows = conn.execute(
            "DELETE FROM installed_modules WHERE module_id = ?1",
            params![module_id],
        )?;
        Ok(rows > 0)
    }

    pub fn export_snapshot(&self) -> Result<StorageSnapshot> {
        let conn = self.conn.lock().expect("storage mutex poisoned");

        let mut core_settings = Vec::new();
        {
            let mut stmt =
                conn.prepare("SELECT key, value_json FROM core_settings ORDER BY key")?;
            let rows = stmt.query_map([], |row| {
                Ok(CoreSettingRecord {
                    key: row.get(0)?,
                    value_json: row.get(1)?,
                })
            })?;
            for r in rows {
                core_settings.push(r?);
            }
        }

        let mut module_configs = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT module_id, key, value_json FROM module_configs ORDER BY module_id, key",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(ConfigEntryRecord {
                    module_id: row.get(0)?,
                    key: row.get(1)?,
                    value_json: row.get(2)?,
                })
            })?;
            for r in rows {
                module_configs.push(r?);
            }
        }

        let mut kv_store = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT module_id, key, value_json, updated_at FROM kv_store ORDER BY module_id, key",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(KvEntryRecord {
                    module_id: row.get(0)?,
                    key: row.get(1)?,
                    value_json: row.get(2)?,
                    updated_at: row.get(3)?,
                })
            })?;
            for r in rows {
                kv_store.push(r?);
            }
        }

        let mut security_users = Vec::new();
        {
            let mut stmt =
                conn.prepare("SELECT user_id, level, note FROM security_users ORDER BY user_id")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            for r in rows {
                let (user_id, lvl_raw, note) = r?;
                security_users.push(SecurityUserRecord {
                    user_id,
                    level: serde_json::from_str(&lvl_raw)?,
                    note,
                });
            }
        }

        let mut targeted_rules = Vec::new();
        {
            let mut stmt =
                conn.prepare("SELECT scope_key, level FROM targeted_rules ORDER BY scope_key")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for r in rows {
                let (scope_key, lvl_raw) = r?;
                targeted_rules.push(TargetedRuleRecord {
                    scope_key,
                    level: serde_json::from_str(&lvl_raw)?,
                });
            }
        }

        drop(conn);
        let installed_modules = self.list_module_records()?;

        Ok(StorageSnapshot {
            core_settings,
            module_configs,
            kv_store,
            security_users,
            targeted_rules,
            installed_modules,
        })
    }

    pub fn import_snapshot(
        &self,
        snapshot: &StorageSnapshot,
        parts: &RestoreParts,
    ) -> Result<RestoreStats> {
        let mut conn = self.conn.lock().expect("storage mutex poisoned");
        let tx = conn.transaction()?;
        let mut stats = RestoreStats::default();

        if parts.core_settings {
            for item in &snapshot.core_settings {
                tx.execute(
                    "INSERT INTO core_settings (key, value_json) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
                    params![item.key, item.value_json],
                )?;
                stats.core_settings += 1;
            }
        }

        if parts.module_configs {
            for item in &snapshot.module_configs {
                tx.execute(
                    "INSERT INTO module_configs (module_id, key, value_json) VALUES (?1, ?2, ?3) ON CONFLICT(module_id, key) DO UPDATE SET value_json = excluded.value_json",
                    params![item.module_id, item.key, item.value_json],
                )?;
                stats.module_configs += 1;
            }
        }

        if parts.kv_store {
            for item in &snapshot.kv_store {
                tx.execute(
                    "INSERT INTO kv_store (module_id, key, value_json, updated_at) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(module_id, key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                    params![item.module_id, item.key, item.value_json, item.updated_at],
                )?;
                stats.kv_entries += 1;
            }
        }

        if parts.security {
            for item in &snapshot.security_users {
                let level_json = serde_json::to_string(&item.level)?;
                tx.execute(
                    "INSERT INTO security_users (user_id, level, note) VALUES (?1, ?2, ?3) ON CONFLICT(user_id) DO UPDATE SET level = excluded.level, note = excluded.note",
                    params![item.user_id, level_json, item.note],
                )?;
                stats.security_users += 1;
            }
            for item in &snapshot.targeted_rules {
                let level_json = serde_json::to_string(&item.level)?;
                tx.execute(
                    "INSERT INTO targeted_rules (scope_key, level) VALUES (?1, ?2) ON CONFLICT(scope_key) DO UPDATE SET level = excluded.level",
                    params![item.scope_key, level_json],
                )?;
                stats.targeted_rules += 1;
            }
        }

        if parts.installed_modules {
            for rec in &snapshot.installed_modules {
                let kind_json = serde_json::to_string(&rec.source_kind)?;
                let caps_vec: Vec<Capability> = rec.granted_caps.0.iter().copied().collect();
                let caps_json = serde_json::to_string(&caps_vec)?;
                tx.execute(
                    "INSERT INTO installed_modules (module_id, source_kind, location, enabled, granted_caps_json) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(module_id) DO UPDATE SET source_kind = excluded.source_kind, location = excluded.location, enabled = excluded.enabled, granted_caps_json = excluded.granted_caps_json",
                    params![
                        rec.module_id,
                        kind_json,
                        rec.location,
                        i32::from(rec.enabled),
                        caps_json
                    ],
                )?;
                stats.modules += 1;
            }
        }

        tx.commit()?;
        Ok(stats)
    }
}
