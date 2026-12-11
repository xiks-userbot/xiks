use crate::config::ConfigManager;
use crate::error::{CoreError, Result};
use crate::storage::Storage;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use xiks_types::{
    Capability, CapabilitySet, ChatKind, ChatScope, CommandAccessPolicy, IncomingMessage,
    SecurityLevel, SecurityRule,
};

/// Enforces both user/chat access control (sudo + sudoers targeted rules)
/// and per-module capability sandboxing.
#[derive(Clone)]
pub struct SecurityManager {
    storage: Storage,
    config: ConfigManager,
    module_caps: Arc<RwLock<BTreeMap<String, CapabilitySet>>>,
}

impl SecurityManager {
    pub fn new(storage: Storage, config: ConfigManager) -> Self {
        Self {
            storage,
            config,
            module_caps: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    pub fn set_module_capabilities(&self, module_id: &str, caps: CapabilitySet) {
        self.module_caps
            .write()
            .expect("caps lock")
            .insert(module_id.to_string(), caps);
    }

    pub fn module_capabilities(&self, module_id: &str) -> CapabilitySet {
        self.module_caps
            .read()
            .expect("caps lock")
            .get(module_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn grant_capability(&self, module_id: &str, cap: Capability) {
        self.module_caps
            .write()
            .expect("caps lock")
            .entry(module_id.to_string())
            .or_default()
            .0
            .insert(cap);
    }

    pub fn revoke_capability(&self, module_id: &str, cap: Capability) {
        if let Some(set) = self
            .module_caps
            .write()
            .expect("caps lock")
            .get_mut(module_id)
        {
            set.0.remove(&cap);
        }
    }

    pub fn require_capability(&self, module_id: &str, cap: Capability) -> Result<()> {
        let caps = self.module_caps.read().expect("caps lock");
        let allowed = caps.get(module_id).is_some_and(|set| set.contains(cap));
        if allowed {
            Ok(())
        } else {
            Err(CoreError::MissingCapability {
                module_id: module_id.to_string(),
                capability: cap,
            })
        }
    }

    pub fn user_level(&self, user_id: i64, is_outgoing: bool) -> Result<SecurityLevel> {
        let owner_id = self.config.core_info().owner_id;
        if is_outgoing || (owner_id != 0 && user_id == owner_id) {
            return Ok(SecurityLevel::Owner);
        }
        Ok(self
            .storage
            .user_level(user_id)?
            .unwrap_or(SecurityLevel::Public))
    }

    pub fn set_user_level(&self, user_id: i64, level: SecurityLevel, note: &str) -> Result<()> {
        self.storage.set_user_level(user_id, level, note)
    }

    pub fn remove_user_level(&self, user_id: i64) -> Result<bool> {
        self.storage.remove_user_level(user_id)
    }

    pub fn list_users(&self) -> Result<Vec<(i64, SecurityLevel, String)>> {
        self.storage.list_security_users()
    }

    pub fn set_targeted_rule(&self, scope_key: &str, level: SecurityLevel) -> Result<()> {
        self.storage.set_targeted_rule(scope_key, level)
    }

    pub fn delete_targeted_rule(&self, scope_key: &str) -> Result<bool> {
        self.storage.delete_targeted_rule(scope_key)
    }

    pub fn list_targeted_rules(&self) -> Result<Vec<(String, SecurityLevel)>> {
        self.storage.list_targeted_rules()
    }

    /// Check whether a user in a message may execute `command` of `module_id` under `rule`.
    pub fn check_command(
        &self,
        module_id: &str,
        command: &str,
        rule: &SecurityRule,
        msg: &IncomingMessage,
    ) -> Result<()> {
        match rule.chat_scope {
            ChatScope::Any => {}
            ChatScope::PrivateOnly => {
                if !matches!(msg.chat_kind, ChatKind::Private | ChatKind::Bot) {
                    return Err(CoreError::AccessDenied {
                        reason: "command is restricted to private chats".into(),
                    });
                }
            }
            ChatScope::GroupsOnly => {
                if !matches!(msg.chat_kind, ChatKind::Group | ChatKind::Supergroup) {
                    return Err(CoreError::AccessDenied {
                        reason: "command is restricted to groups".into(),
                    });
                }
            }
        }

        let user_id = msg.sender_id.unwrap_or(0);
        let actual_level = self.user_level(user_id, msg.is_outgoing)?;
        if actual_level == SecurityLevel::Owner {
            return Ok(());
        }

        let info = self.config.core_info();
        let deny = |reason: String, required: SecurityLevel| {
            // Log blocks for known sudo users without spamming on random Public chat traffic.
            if actual_level < SecurityLevel::Public {
                tracing::info!(
                    user_id,
                    ?actual_level,
                    %module_id,
                    %command,
                    ?required,
                    command_access = info.command_access.as_str(),
                    %reason,
                    "command denied by security policy"
                );
            }
            Err(CoreError::AccessDenied { reason })
        };

        if info.command_access == CommandAccessPolicy::Owner {
            return deny(
                "command access is restricted to 'owner' policy".into(),
                SecurityLevel::Owner,
            );
        }

        let targeted = self.resolve_targeted_override(module_id, command, msg.chat_id, user_id)?;
        let targeted_level = targeted.as_ref().map(|(lvl, _)| *lvl);
        let is_scoped_override = targeted.as_ref().is_some_and(|(_, scoped)| *scoped);

        if !is_scoped_override && !info.command_access.allows_level(actual_level) {
            return deny(
                format!(
                    "command access is restricted to '{}' policy",
                    info.command_access.as_str()
                ),
                targeted_level.unwrap_or(rule.level),
            );
        }

        let required_level = targeted_level.unwrap_or(rule.level);

        if required_level == SecurityLevel::Disabled {
            return deny("command is disabled".into(), SecurityLevel::Disabled);
        }

        // SecurityLevel ordering: Owner < Sudo < Public < Disabled.
        if actual_level <= required_level {
            Ok(())
        } else {
            deny(
                format!(
                    "requires {:?} access (user has {:?})",
                    required_level, actual_level
                ),
                required_level,
            )
        }
    }

    pub fn check_ui_actor(&self, actor_user_id: i64, session_owner_id: i64) -> Result<()> {
        let info = self.config.core_info();
        let level = self.user_level(actor_user_id, false)?;
        if info
            .ui_access
            .allows(actor_user_id, session_owner_id, level)
        {
            Ok(())
        } else {
            Err(CoreError::AccessDenied {
                reason: format!(
                    "UI access is restricted to '{}' policy",
                    info.ui_access.as_str()
                ),
            })
        }
    }

    fn resolve_targeted_override(
        &self,
        module_id: &str,
        command: &str,
        chat_id: i64,
        user_id: i64,
    ) -> Result<Option<(SecurityLevel, bool)>> {
        let candidates = [
            (format!("cmd:{command}@chat:{chat_id}:user:{user_id}"), true),
            (format!("cmd:{command}@user:{user_id}"), true),
            (format!("cmd:{command}@chat:{chat_id}"), true),
            (format!("cmd:{command}"), false),
            (
                format!("mod:{module_id}@chat:{chat_id}:user:{user_id}"),
                true,
            ),
            (format!("mod:{module_id}@user:{user_id}"), true),
            (format!("mod:{module_id}@chat:{chat_id}"), true),
            (format!("mod:{module_id}"), false),
        ];
        for (key, scoped) in candidates {
            if let Some(level) = self.storage.targeted_rule(&key)? {
                return Ok(Some((level, scoped)));
            }
        }
        Ok(None)
    }
}
