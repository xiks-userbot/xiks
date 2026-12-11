use crate::error::{CoreError, Result};
use crate::storage::Storage;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use xiks_types::{ConfigField, ConfigSchema, ConfigValue, CoreInfo};

const CORE_INFO_KEY: &str = "core_info";

#[derive(Clone)]
pub struct ConfigManager {
    storage: Storage,
    core_info: Arc<RwLock<CoreInfo>>,
    schemas: Arc<RwLock<BTreeMap<String, ConfigSchema>>>,
}

impl ConfigManager {
    pub fn new(storage: Storage, initial_core: CoreInfo) -> Result<Self> {
        let persisted = storage.core_get::<CoreInfo>(CORE_INFO_KEY)?;
        let core = match persisted {
            Some(mut saved) => {
                if saved.owner_id == 0 && initial_core.owner_id != 0 {
                    saved.owner_id = initial_core.owner_id;
                }
                if saved.inline_bot_username.is_none() {
                    saved.inline_bot_username = initial_core.inline_bot_username;
                }
                if saved.prefixes.is_empty() {
                    saved.prefixes = vec![".".into()];
                }
                if !initial_core.plugins_dir.trim().is_empty() {
                    saved.plugins_dir = initial_core.plugins_dir;
                } else if saved.plugins_dir.trim().is_empty() {
                    saved.plugins_dir = "plugins".into();
                }
                if !initial_core.data_dir.trim().is_empty() {
                    saved.data_dir = initial_core.data_dir;
                } else if saved.data_dir.trim().is_empty() {
                    saved.data_dir = "data".into();
                }
                if !initial_core.config_path.trim().is_empty() {
                    saved.config_path = initial_core.config_path;
                } else if saved.config_path.trim().is_empty() {
                    saved.config_path = "xiks.toml".into();
                }
                saved.version = initial_core.version;
                saved
            }
            None => {
                let mut seeded = initial_core;
                if seeded.prefixes.is_empty() {
                    seeded.prefixes = vec![".".into()];
                }
                if seeded.plugins_dir.trim().is_empty() {
                    seeded.plugins_dir = "plugins".into();
                }
                storage.core_set(CORE_INFO_KEY, &seeded)?;
                seeded
            }
        };
        Ok(Self {
            storage,
            core_info: Arc::new(RwLock::new(core)),
            schemas: Arc::new(RwLock::new(BTreeMap::new())),
        })
    }

    pub fn core_info(&self) -> CoreInfo {
        self.core_info.read().expect("core_info lock").clone()
    }

    pub fn update_core_info(&self, f: impl FnOnce(&mut CoreInfo)) -> Result<CoreInfo> {
        let updated = {
            let mut guard = self.core_info.write().expect("core_info lock");
            f(&mut guard);
            guard.clone()
        };
        self.storage.core_set(CORE_INFO_KEY, &updated)?;
        Ok(updated)
    }

    pub fn register_schema(&self, module_id: &str, schema: ConfigSchema) {
        self.schemas
            .write()
            .expect("schemas lock")
            .insert(module_id.to_string(), schema);
    }

    pub fn unregister_schema(&self, module_id: &str) {
        self.schemas
            .write()
            .expect("schemas lock")
            .remove(module_id);
    }

    pub fn schema(&self, module_id: &str) -> Option<ConfigSchema> {
        self.schemas
            .read()
            .expect("schemas lock")
            .get(module_id)
            .cloned()
    }

    pub fn registered_modules(&self) -> Vec<String> {
        self.schemas
            .read()
            .expect("schemas lock")
            .keys()
            .cloned()
            .collect()
    }

    pub fn get(&self, module_id: &str, key: &str) -> Result<Option<ConfigValue>> {
        if let Some(raw) = self.storage.config_get_raw(module_id, key)? {
            let val: ConfigValue = serde_json::from_str(&raw)?;
            return Ok(Some(val));
        }
        let schemas = self.schemas.read().expect("schemas lock");
        Ok(schemas
            .get(module_id)
            .and_then(|s| s.field(key))
            .map(|f| f.default.clone()))
    }

    pub fn set(&self, module_id: &str, key: &str, value: ConfigValue) -> Result<ConfigValue> {
        let field = self.resolve_field(module_id, key)?;
        field.validator.validate(&value)?;
        let json = serde_json::to_string(&value)?;
        self.storage.config_set_raw(module_id, key, &json)?;
        Ok(value)
    }

    pub fn set_from_text(&self, module_id: &str, key: &str, raw_text: &str) -> Result<ConfigValue> {
        let field = self.resolve_field(module_id, key)?;
        let parsed = field.validator.parse_text(raw_text)?;
        let json = serde_json::to_string(&parsed)?;
        self.storage.config_set_raw(module_id, key, &json)?;
        Ok(parsed)
    }

    pub fn reset(&self, module_id: &str, key: &str) -> Result<ConfigValue> {
        let field = self.resolve_field(module_id, key)?;
        self.storage.config_delete(module_id, key)?;
        Ok(field.default)
    }

    pub fn entries(&self, module_id: &str) -> Result<Vec<(ConfigField, ConfigValue)>> {
        let schema = self
            .schema(module_id)
            .ok_or_else(|| CoreError::UnknownModule(module_id.to_string()))?;
        let mut out = Vec::with_capacity(schema.fields.len());
        for field in schema.fields {
            let val = self
                .get(module_id, &field.key)?
                .unwrap_or_else(|| field.default.clone());
            out.push((field, val));
        }
        Ok(out)
    }

    fn resolve_field(&self, module_id: &str, key: &str) -> Result<ConfigField> {
        let schemas = self.schemas.read().expect("schemas lock");
        let schema = schemas
            .get(module_id)
            .ok_or_else(|| CoreError::UnknownModule(module_id.to_string()))?;
        schema
            .field(key)
            .cloned()
            .ok_or_else(|| CoreError::UnknownConfigKey {
                module_id: module_id.to_string(),
                key: key.to_string(),
            })
    }
}
