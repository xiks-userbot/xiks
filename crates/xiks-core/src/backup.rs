use crate::error::{CoreError, Result};
use crate::module_source::sanitize_file_name;
use crate::storage::{
    CoreSettingRecord, ModuleRecord, RestoreParts, RestoreStats, Storage, StorageSnapshot,
};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use xiks_types::{CoreInfo, ModuleSourceKind};

const MAX_ARCHIVE_BYTES: usize = 128 * 1024 * 1024;
const TAR_BLOCK_SIZE: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupSection {
    Core,
    Configs,
    Kv,
    Security,
    Modules,
    Toml,
    Sessions,
}

impl BackupSection {
    pub fn as_str(self) -> &'static str {
        match self {
            BackupSection::Core => "core",
            BackupSection::Configs => "configs",
            BackupSection::Kv => "kv",
            BackupSection::Security => "security",
            BackupSection::Modules => "modules",
            BackupSection::Toml => "toml",
            BackupSection::Sessions => "sessions",
        }
    }

    pub fn parse_many(token: &str) -> Result<Vec<Self>> {
        let norm = token.trim().to_ascii_lowercase();
        match norm.as_str() {
            "core" | "settings" => Ok(vec![Self::Core]),
            "cfg" | "config" | "configs" => Ok(vec![Self::Configs]),
            "kv" | "storage" => Ok(vec![Self::Kv]),
            "sec" | "security" | "sudo" | "sudoers" => Ok(vec![Self::Security]),
            "mod" | "mods" | "module" | "modules" | "plugins" => Ok(vec![Self::Modules]),
            "toml" | "xiks.toml" => Ok(vec![Self::Toml]),
            "session" | "sessions" => Ok(vec![Self::Sessions]),
            "data" | "db" => Ok(vec![Self::Core, Self::Configs, Self::Kv, Self::Security]),
            "safe" | "default" => Ok(vec![
                Self::Core,
                Self::Configs,
                Self::Kv,
                Self::Security,
                Self::Modules,
            ]),
            "all" | "*" => Ok(vec![
                Self::Core,
                Self::Configs,
                Self::Kv,
                Self::Security,
                Self::Modules,
                Self::Toml,
                Self::Sessions,
            ]),
            other => Err(CoreError::Ui(format!(
                "неизвестная секция бэкапа '{other}' (доступны: core, configs, kv, security, modules, toml, sessions, data, all)"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSectionSelection {
    pub core: bool,
    pub configs: bool,
    pub kv: bool,
    pub security: bool,
    pub modules: bool,
    pub toml: bool,
    pub sessions: bool,
}

impl Default for BackupSectionSelection {
    fn default() -> Self {
        Self {
            core: true,
            configs: true,
            kv: true,
            security: true,
            modules: true,
            toml: false,
            sessions: false,
        }
    }
}

impl BackupSectionSelection {
    pub fn none() -> Self {
        Self {
            core: false,
            configs: false,
            kv: false,
            security: false,
            modules: false,
            toml: false,
            sessions: false,
        }
    }

    pub fn set(&mut self, section: BackupSection, enabled: bool) {
        match section {
            BackupSection::Core => self.core = enabled,
            BackupSection::Configs => self.configs = enabled,
            BackupSection::Kv => self.kv = enabled,
            BackupSection::Security => self.security = enabled,
            BackupSection::Modules => self.modules = enabled,
            BackupSection::Toml => self.toml = enabled,
            BackupSection::Sessions => self.sessions = enabled,
        }
    }

    pub fn apply_spec_list(&mut self, raw: &str, enable: bool) -> Result<()> {
        for part in raw.split([',', ' ', ';']).filter(|s| !s.trim().is_empty()) {
            for sec in BackupSection::parse_many(part)? {
                self.set(sec, enable);
            }
        }
        Ok(())
    }

    pub fn enabled_sections(&self) -> Vec<BackupSection> {
        let mut out = Vec::new();
        if self.core {
            out.push(BackupSection::Core);
        }
        if self.configs {
            out.push(BackupSection::Configs);
        }
        if self.kv {
            out.push(BackupSection::Kv);
        }
        if self.security {
            out.push(BackupSection::Security);
        }
        if self.modules {
            out.push(BackupSection::Modules);
        }
        if self.toml {
            out.push(BackupSection::Toml);
        }
        if self.sessions {
            out.push(BackupSection::Sessions);
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.enabled_sections().is_empty()
    }
}

/// Fine-grained module selector supporting `*`, `none`, explicit names/IDs, and `-excluded` patterns.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleFilter {
    pub none: bool,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

impl ModuleFilter {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn parse(raw: &str) -> Self {
        let mut out = Self::default();
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "*" || trimmed.eq_ignore_ascii_case("all") {
            return out;
        }
        if trimmed.eq_ignore_ascii_case("none") || trimmed == "-*" || trimmed == "!*" {
            out.none = true;
            return out;
        }

        for raw_tok in trimmed.split([',', ' ', ';']) {
            let tok = raw_tok.trim();
            if tok.is_empty() || tok == "*" || tok.eq_ignore_ascii_case("all") {
                continue;
            }
            if tok.eq_ignore_ascii_case("none") || tok == "-*" || tok == "!*" {
                out.none = true;
                out.include.clear();
                return out;
            }
            if let Some(neg) = tok.strip_prefix('-').or_else(|| tok.strip_prefix('!')) {
                let clean = neg.trim().to_ascii_lowercase();
                if !clean.is_empty() {
                    out.exclude.push(clean);
                }
            } else {
                out.include.push(tok.to_ascii_lowercase());
            }
        }
        out
    }

    pub fn is_unrestricted(&self) -> bool {
        !self.none && self.include.is_empty() && self.exclude.is_empty()
    }

    pub fn matches_module(&self, module_id: &str, location: Option<&str>) -> bool {
        if self.none {
            return false;
        }
        let matches_any = |patterns: &[String]| -> bool {
            patterns
                .iter()
                .any(|pat| pattern_matches(pat, module_id, location))
        };
        if !self.include.is_empty() && !matches_any(&self.include) {
            return false;
        }
        if matches_any(&self.exclude) {
            return false;
        }
        true
    }
}

fn pattern_matches(pattern: &str, module_id: &str, location: Option<&str>) -> bool {
    let mid = module_id.to_ascii_lowercase();
    let pat = pattern.trim().to_ascii_lowercase();
    if pat.is_empty() {
        return false;
    }
    if let Some(prefix) = pat.strip_suffix('*') {
        if mid.starts_with(prefix) {
            return true;
        }
    }
    if mid == pat || mid.rsplit('.').next() == Some(pat.as_str()) {
        return true;
    }
    if let Some(loc) = location {
        let p = Path::new(loc);
        if let Some(file_name) = p.file_name().and_then(|s| s.to_str())
            && file_name.eq_ignore_ascii_case(&pat)
        {
            return true;
        }
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str())
            && stem.eq_ignore_ascii_case(&pat)
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupFileEntry {
    pub path: String,
    pub size: usize,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupModuleEntry {
    pub record: ModuleRecord,
    pub archive_path: Option<String>,
    pub file_name: Option<String>,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    pub format_version: u32,
    pub xiks_version: String,
    pub created_at: i64,
    pub owner_id: i64,
    pub sections: Vec<BackupSection>,
    pub modules_filter: ModuleFilter,
    #[serde(default)]
    pub module_ids: Vec<String>,
    #[serde(default)]
    pub counts: BackupCounts,
    #[serde(default)]
    pub files: Vec<BackupFileEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupCounts {
    pub core_settings: usize,
    pub module_configs: usize,
    pub kv_entries: usize,
    pub security_users: usize,
    pub targeted_rules: usize,
    pub modules: usize,
    pub module_files: usize,
    pub toml: bool,
    pub sessions: usize,
}

#[derive(Debug, Clone)]
pub struct BackupOptions {
    pub sections: BackupSectionSelection,
    pub modules: ModuleFilter,
    pub scope_config_and_kv_to_filtered_modules: bool,
}

impl Default for BackupOptions {
    fn default() -> Self {
        Self {
            sections: BackupSectionSelection::default(),
            modules: ModuleFilter::all(),
            scope_config_and_kv_to_filtered_modules: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CreatedBackup {
    pub file_name: String,
    pub archive_bytes: Vec<u8>,
    pub manifest: BackupManifest,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct BackupInspection {
    pub manifest: BackupManifest,
    pub raw_files: usize,
}

#[derive(Debug, Clone)]
pub struct RestoreOptions {
    pub sections: BackupSectionSelection,
    pub modules: ModuleFilter,
    pub overwrite_files: bool,
    pub dry_run: bool,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        Self {
            sections: BackupSectionSelection::default(),
            modules: ModuleFilter::all(),
            overwrite_files: false,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RestoreSummary {
    pub dry_run: bool,
    pub stats: RestoreStats,
    pub restored_modules: Vec<ModuleRecord>,
    pub restored_files: Vec<PathBuf>,
    pub skipped: Vec<String>,
    pub warnings: Vec<String>,
    pub manifest: Option<BackupManifest>,
}

/// Create a deterministic compressed `.tar.gz` backup of Xiks state and selected modules.
pub fn create_backup(
    storage: &Storage,
    info: &CoreInfo,
    opts: &BackupOptions,
) -> Result<CreatedBackup> {
    if opts.sections.is_empty() {
        return Err(CoreError::Ui("не выбрана ни одна секция для бэкапа".into()));
    }

    let full = storage.export_snapshot()?;
    let mut snapshot = StorageSnapshot::default();
    let mut warnings = Vec::new();
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut counts = BackupCounts::default();

    let module_is_included = |mid: &str, loc: Option<&str>| -> bool {
        if mid.starts_with("core.") {
            return true;
        }
        if opts.modules.is_unrestricted() || !opts.scope_config_and_kv_to_filtered_modules {
            return true;
        }
        opts.modules.matches_module(mid, loc)
    };

    if opts.sections.core {
        snapshot.core_settings = full.core_settings;
        counts.core_settings = snapshot.core_settings.len();
    }
    if opts.sections.configs {
        snapshot.module_configs = full
            .module_configs
            .into_iter()
            .filter(|c| module_is_included(&c.module_id, None))
            .collect();
        counts.module_configs = snapshot.module_configs.len();
    }
    if opts.sections.kv {
        snapshot.kv_store = full
            .kv_store
            .into_iter()
            .filter(|k| module_is_included(&k.module_id, None))
            .collect();
        counts.kv_entries = snapshot.kv_store.len();
    }
    if opts.sections.security {
        snapshot.security_users = full.security_users;
        snapshot.targeted_rules = full.targeted_rules;
        counts.security_users = snapshot.security_users.len();
        counts.targeted_rules = snapshot.targeted_rules.len();
    }

    let mut module_entries = Vec::new();
    let mut module_ids = Vec::new();
    if opts.sections.modules && !opts.modules.none {
        let mut seen_archive_paths = BTreeSet::new();
        for rec in full.installed_modules {
            if !opts
                .modules
                .matches_module(&rec.module_id, Some(&rec.location))
            {
                continue;
            }
            snapshot.installed_modules.push(rec.clone());
            module_ids.push(rec.module_id.clone());

            let src_path = Path::new(&rec.location);
            let (archive_path, file_name, sha256) = if src_path.is_file() {
                match std::fs::read(src_path) {
                    Ok(bytes) => {
                        let fallback_ext = match rec.source_kind {
                            ModuleSourceKind::Wasm => "wasm",
                            ModuleSourceKind::HikkaBridge | ModuleSourceKind::PyrogramBridge => {
                                "py"
                            }
                            _ => "bin",
                        };
                        let raw_name = src_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("module");
                        let safe_name = sanitize_file_name(
                            raw_name,
                            Some(&format!(".{fallback_ext}")),
                            &format!("mod.{fallback_ext}"),
                        );
                        let safe_id = sanitize_id_dir(&rec.module_id);
                        let mut rel_path = format!("modules/files/{safe_id}/{safe_name}");
                        let mut n = 1usize;
                        while !seen_archive_paths.insert(rel_path.clone()) {
                            rel_path = format!("modules/files/{safe_id}/{n}_{safe_name}");
                            n += 1;
                        }
                        let digest = sha256_hex(&bytes);
                        entries.push((rel_path.clone(), bytes));
                        counts.module_files += 1;
                        (Some(rel_path), Some(safe_name), Some(digest))
                    }
                    Err(err) => {
                        warnings.push(format!(
                            "Не удалось прочитать файл модуля '{}' ({}): {err}",
                            rec.module_id, rec.location
                        ));
                        (None, None, None)
                    }
                }
            } else {
                warnings.push(format!(
                    "Файл модуля '{}' не найден на диске: {}",
                    rec.module_id, rec.location
                ));
                (None, None, None)
            };

            module_entries.push(BackupModuleEntry {
                record: rec,
                archive_path,
                file_name,
                sha256,
            });
        }
        counts.modules = module_entries.len();
    }

    if !snapshot.core_settings.is_empty() {
        entries.push((
            "core/settings.json".into(),
            serde_json::to_vec_pretty(&snapshot.core_settings)?,
        ));
    }
    if !snapshot.module_configs.is_empty() || opts.sections.configs {
        entries.push((
            "config/module_configs.json".into(),
            serde_json::to_vec_pretty(&snapshot.module_configs)?,
        ));
    }
    if !snapshot.kv_store.is_empty() || opts.sections.kv {
        entries.push((
            "storage/kv_store.json".into(),
            serde_json::to_vec_pretty(&snapshot.kv_store)?,
        ));
    }
    if opts.sections.security {
        entries.push((
            "security/users.json".into(),
            serde_json::to_vec_pretty(&snapshot.security_users)?,
        ));
        entries.push((
            "security/rules.json".into(),
            serde_json::to_vec_pretty(&snapshot.targeted_rules)?,
        ));
    }
    if opts.sections.modules && !opts.modules.none {
        entries.push((
            "modules/registry.json".into(),
            serde_json::to_vec_pretty(&module_entries)?,
        ));
    }

    if opts.sections.toml {
        let cfg_path = Path::new(&info.config_path);
        if cfg_path.is_file() {
            let bytes = std::fs::read(cfg_path)?;
            entries.push(("config/xiks.toml".into(), bytes));
            counts.toml = true;
        } else {
            warnings.push(format!(
                "Файл конфигурации '{}' не найден",
                info.config_path
            ));
        }
    }

    if opts.sections.sessions {
        let data_dir = Path::new(&info.data_dir);
        for sess_name in ["user.session", "bot.session"] {
            let p = data_dir.join(sess_name);
            if p.is_file() {
                let bytes = std::fs::read(&p)?;
                entries.push((format!("sessions/{sess_name}"), bytes));
                counts.sessions += 1;
            }
        }
        if counts.sessions == 0 {
            warnings.push(format!(
                "Файлы сессий не найдены в '{}'",
                data_dir.display()
            ));
        }
    }

    let created_at = unix_now_secs();
    let files_meta: Vec<BackupFileEntry> = entries
        .iter()
        .map(|(path, data)| BackupFileEntry {
            path: path.clone(),
            size: data.len(),
            sha256: sha256_hex(data),
        })
        .collect();

    let manifest = BackupManifest {
        format_version: 1,
        xiks_version: info.version.clone(),
        created_at,
        owner_id: info.owner_id,
        sections: opts.sections.enabled_sections(),
        modules_filter: opts.modules.clone(),
        module_ids,
        counts,
        files: files_meta,
    };

    let mut all_entries = Vec::with_capacity(entries.len() + 1);
    all_entries.push((
        "manifest.json".into(),
        serde_json::to_vec_pretty(&manifest)?,
    ));
    all_entries.extend(entries);

    let archive_bytes = write_tar_gz(&all_entries, created_at as u64)?;
    let file_name = format!("xiks-backup-{created_at}.tar.gz");

    Ok(CreatedBackup {
        file_name,
        archive_bytes,
        manifest,
        warnings,
    })
}

/// Inspect a `.tar.gz` backup archive and validate its checksums without mutating host state.
pub fn inspect_backup(archive_bytes: &[u8]) -> Result<BackupInspection> {
    let files = read_tar_gz_verified(archive_bytes)?;
    let manifest_raw = files
        .get("manifest.json")
        .ok_or_else(|| CoreError::Ui("некорректный бэкап: отсутствует manifest.json".into()))?;
    let manifest: BackupManifest = serde_json::from_slice(manifest_raw)?;
    Ok(BackupInspection {
        manifest,
        raw_files: files.len(),
    })
}

/// Restore selected sections and modules from a `.tar.gz` backup archive.
pub fn restore_backup(
    storage: &Storage,
    info: &CoreInfo,
    archive_bytes: &[u8],
    opts: &RestoreOptions,
) -> Result<RestoreSummary> {
    if opts.sections.is_empty() {
        return Err(CoreError::Ui(
            "не выбрана ни одна секция для восстановления".into(),
        ));
    }

    let files = read_tar_gz_verified(archive_bytes)?;
    let manifest_raw = files
        .get("manifest.json")
        .ok_or_else(|| CoreError::Ui("некорректный бэкап: отсутствует manifest.json".into()))?;
    let manifest: BackupManifest = serde_json::from_slice(manifest_raw)?;
    if manifest.format_version != 1 {
        return Err(CoreError::Ui(format!(
            "неподдерживаемая версия формата бэкапа: {}",
            manifest.format_version
        )));
    }

    let mut summary = RestoreSummary {
        dry_run: opts.dry_run,
        manifest: Some(manifest.clone()),
        ..Default::default()
    };

    let mut snapshot = StorageSnapshot::default();
    let mut parts = RestoreParts::default();

    let scope_filter = |mid: &str, loc: Option<&str>| -> bool {
        if opts.modules.is_unrestricted() || mid.starts_with("core.") {
            return true;
        }
        opts.modules.matches_module(mid, loc)
    };

    if opts.sections.core
        && let Some(raw) = files.get("core/settings.json")
    {
        let mut recs: Vec<CoreSettingRecord> = serde_json::from_slice(raw)?;
        for rec in &mut recs {
            if rec.key == "core_info"
                && let Ok(mut parsed) = serde_json::from_str::<CoreInfo>(&rec.value_json)
            {
                // Preserve host-local directories, runtime paths, and active account binding.
                parsed.version = info.version.clone();
                if info.owner_id != 0 {
                    parsed.owner_id = info.owner_id;
                }
                if info.inline_bot_username.is_some() {
                    parsed.inline_bot_username = info.inline_bot_username.clone();
                }
                parsed.data_dir = info.data_dir.clone();
                parsed.plugins_dir = info.plugins_dir.clone();
                parsed.config_path = info.config_path.clone();
                rec.value_json = serde_json::to_string(&parsed)?;
            }
        }
        snapshot.core_settings = recs;
        parts.core_settings = true;
    }

    if opts.sections.configs
        && let Some(raw) = files.get("config/module_configs.json")
    {
        let parsed: Vec<crate::storage::ConfigEntryRecord> = serde_json::from_slice(raw)?;
        snapshot.module_configs = parsed
            .into_iter()
            .filter(|c| scope_filter(&c.module_id, None))
            .collect();
        parts.module_configs = true;
    }

    if opts.sections.kv
        && let Some(raw) = files.get("storage/kv_store.json")
    {
        let parsed: Vec<crate::storage::KvEntryRecord> = serde_json::from_slice(raw)?;
        snapshot.kv_store = parsed
            .into_iter()
            .filter(|k| scope_filter(&k.module_id, None))
            .collect();
        parts.kv_store = true;
    }

    if opts.sections.security {
        if let Some(raw) = files.get("security/users.json") {
            snapshot.security_users = serde_json::from_slice(raw)?;
            parts.security = true;
        }
        if let Some(raw) = files.get("security/rules.json") {
            snapshot.targeted_rules = serde_json::from_slice(raw)?;
            parts.security = true;
        }
    }

    let mut pending_writes: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let plugins_dir = PathBuf::from(&info.plugins_dir);
    let py_dir = PathBuf::from(&info.data_dir).join("py_modules");

    if opts.sections.modules
        && !opts.modules.none
        && let Some(raw) = files.get("modules/registry.json")
    {
        let mod_entries: Vec<BackupModuleEntry> = serde_json::from_slice(raw)?;
        for mut entry in mod_entries {
            if !opts
                .modules
                .matches_module(&entry.record.module_id, Some(&entry.record.location))
            {
                continue;
            }
            if let Some(arc_path) = &entry.archive_path {
                let Some(blob) = files.get(arc_path) else {
                    summary.warnings.push(format!(
                        "Файл '{}' для модуля '{}' отсутствует в архиве",
                        arc_path, entry.record.module_id
                    ));
                    continue;
                };
                let target_dir = match entry.record.source_kind {
                    ModuleSourceKind::HikkaBridge | ModuleSourceKind::PyrogramBridge => &py_dir,
                    _ => &plugins_dir,
                };
                let fallback_ext = match entry.record.source_kind {
                    ModuleSourceKind::Wasm => ".wasm",
                    ModuleSourceKind::HikkaBridge | ModuleSourceKind::PyrogramBridge => ".py",
                    _ => ".bin",
                };
                let file_name = entry
                    .file_name
                    .as_deref()
                    .map(|n| sanitize_file_name(n, Some(fallback_ext), "restored_mod"))
                    .unwrap_or_else(|| {
                        format!(
                            "{}{}",
                            sanitize_id_dir(&entry.record.module_id),
                            fallback_ext
                        )
                    });
                let dest = target_dir.join(&file_name);
                if dest.exists() && !opts.overwrite_files {
                    summary.skipped.push(format!(
                        "{} (файл '{}' уже существует — используйте --force)",
                        entry.record.module_id,
                        dest.display()
                    ));
                    continue;
                }
                entry.record.location = dest.to_string_lossy().to_string();
                pending_writes.push((dest, blob.clone()));
            }
            snapshot.installed_modules.push(entry.record);
        }
        parts.installed_modules = true;
    }

    if opts.sections.toml {
        if let Some(toml_bytes) = files.get("config/xiks.toml") {
            let dest = PathBuf::from(&info.config_path);
            if dest.exists() && !opts.overwrite_files {
                summary.skipped.push(format!(
                    "xiks.toml (уже существует — используйте --force для перезаписи {})",
                    dest.display()
                ));
            } else {
                pending_writes.push((dest, toml_bytes.clone()));
            }
        }
    }

    if opts.sections.sessions {
        let data_dir = Path::new(&info.data_dir);
        for sess_name in ["user.session", "bot.session"] {
            let arc = format!("sessions/{sess_name}");
            if let Some(bytes) = files.get(&arc) {
                let dest = data_dir.join(sess_name);
                if dest.exists() && !opts.overwrite_files {
                    summary.skipped.push(format!(
                        "{sess_name} (уже существует — используйте --force)"
                    ));
                } else {
                    pending_writes.push((dest, bytes.clone()));
                }
            }
        }
    }

    if opts.dry_run {
        summary.stats = RestoreStats {
            core_settings: snapshot.core_settings.len(),
            module_configs: snapshot.module_configs.len(),
            kv_entries: snapshot.kv_store.len(),
            security_users: snapshot.security_users.len(),
            targeted_rules: snapshot.targeted_rules.len(),
            modules: snapshot.installed_modules.len(),
        };
        summary.restored_files = pending_writes.into_iter().map(|(p, _)| p).collect();
        summary.restored_modules = snapshot.installed_modules;
        return Ok(summary);
    }

    for (dest, bytes) in pending_writes {
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dest, bytes)?;
        summary.restored_files.push(dest);
    }

    summary.stats = storage.import_snapshot(&snapshot, &parts)?;
    summary.restored_modules = snapshot.installed_modules;
    Ok(summary)
}

fn read_tar_gz_verified(archive_bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    let files = read_tar_gz(archive_bytes)?;
    if let Some(manifest_raw) = files.get("manifest.json")
        && let Ok(manifest) = serde_json::from_slice::<BackupManifest>(manifest_raw)
    {
        for entry in &manifest.files {
            let actual = files.get(&entry.path).ok_or_else(|| {
                CoreError::Ui(format!("повреждённый бэкап: отсутствует '{}'", entry.path))
            })?;
            let actual_hash = sha256_hex(actual);
            if !actual_hash.eq_ignore_ascii_case(&entry.sha256) {
                return Err(CoreError::Ui(format!(
                    "ошибка контрольной суммы SHA-256 для '{}'",
                    entry.path
                )));
            }
        }
    }
    Ok(files)
}

/// Write entries into a deterministic POSIX USTAR `.tar.gz` byte buffer.
pub fn write_tar_gz(entries: &[(String, Vec<u8>)], mtime: u64) -> Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    for (raw_path, data) in entries {
        let clean = sanitize_archive_path(raw_path)?;
        let header = build_ustar_header(&clean, data.len(), mtime)?;
        encoder.write_all(&header)?;
        encoder.write_all(data)?;
        let rem = data.len() % TAR_BLOCK_SIZE;
        if rem != 0 {
            let pad = vec![0u8; TAR_BLOCK_SIZE - rem];
            encoder.write_all(&pad)?;
        }
    }
    // POSIX tar ends with two zeroed 512-byte blocks.
    encoder.write_all(&[0u8; TAR_BLOCK_SIZE * 2])?;
    encoder.finish().map_err(Into::into)
}

/// Decode a `.tar.gz` byte buffer safely with path traversal and bomb size checks.
pub fn read_tar_gz(archive_bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    let decoder = GzDecoder::new(archive_bytes);
    let mut tar_raw = Vec::new();
    let mut limited = decoder.take((MAX_ARCHIVE_BYTES + 1) as u64);
    limited.read_to_end(&mut tar_raw)?;
    if tar_raw.len() > MAX_ARCHIVE_BYTES {
        return Err(CoreError::Ui(format!(
            "архив превышает допустимый распакованный размер ({MAX_ARCHIVE_BYTES} байт)"
        )));
    }

    let mut out = BTreeMap::new();
    let mut pos = 0usize;
    let mut gnu_longname: Option<String> = None;

    while pos + TAR_BLOCK_SIZE <= tar_raw.len() {
        let hdr = &tar_raw[pos..pos + TAR_BLOCK_SIZE];
        pos += TAR_BLOCK_SIZE;
        if hdr.iter().all(|&b| b == 0) {
            break;
        }

        verify_ustar_checksum(hdr)?;

        let size = parse_octal(&hdr[124..136])?;
        let padded = size.div_ceil(TAR_BLOCK_SIZE) * TAR_BLOCK_SIZE;
        if pos.saturating_add(padded) > tar_raw.len() {
            return Err(CoreError::Ui("неожиданный конец tar-архива".into()));
        }
        let payload = &tar_raw[pos..pos + size];
        pos += padded;

        let typeflag = hdr[156];
        if typeflag == b'L' {
            let raw_name = String::from_utf8_lossy(payload)
                .trim_end_matches('\0')
                .to_string();
            gnu_longname = Some(raw_name);
            continue;
        }
        if typeflag == b'x' || typeflag == b'g' || typeflag == b'5' {
            gnu_longname = None;
            continue;
        }
        if typeflag != b'0' && typeflag != 0 {
            gnu_longname = None;
            continue;
        }

        let name = if let Some(long) = gnu_longname.take() {
            long
        } else {
            let base = read_cstr(&hdr[0..100]);
            let prefix = read_cstr(&hdr[345..500]);
            if prefix.is_empty() {
                base
            } else {
                format!("{prefix}/{base}")
            }
        };
        let clean = sanitize_archive_path(&name)?;
        out.insert(clean, payload.to_vec());
    }

    Ok(out)
}

fn build_ustar_header(path: &str, size: usize, mtime: u64) -> Result<[u8; TAR_BLOCK_SIZE]> {
    let (prefix, name) = split_ustar_name(path)?;
    let mut hdr = [0u8; TAR_BLOCK_SIZE];
    hdr[..name.len()].copy_from_slice(name.as_bytes());
    hdr[100..108].copy_from_slice(b"0000644\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let size_str = format!("{size:011o}\0");
    hdr[124..136].copy_from_slice(size_str.as_bytes());
    let mtime_str = format!("{mtime:011o}\0");
    hdr[136..148].copy_from_slice(mtime_str.as_bytes());
    hdr[148..156].copy_from_slice(b"        ");
    hdr[156] = b'0';
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    if !prefix.is_empty() {
        hdr[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    }
    let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    let sum_str = format!("{sum:06o}\0 ");
    hdr[148..156].copy_from_slice(sum_str.as_bytes());
    Ok(hdr)
}

fn split_ustar_name(path: &str) -> Result<(&str, &str)> {
    if path.len() <= 100 {
        return Ok(("", path));
    }
    for (idx, ch) in path.char_indices() {
        if ch == '/' && idx <= 155 {
            let tail = &path[idx + 1..];
            if !tail.is_empty() && tail.len() <= 100 {
                return Ok((&path[..idx], tail));
            }
        }
    }
    Err(CoreError::Ui(format!(
        "путь в архиве превышает лимит USTAR (255 байт): '{path}'"
    )))
}

fn verify_ustar_checksum(hdr: &[u8]) -> Result<()> {
    let expected = parse_octal(&hdr[148..156])? as u32;
    let actual: u32 = hdr
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                32u32
            } else {
                u32::from(b)
            }
        })
        .sum();
    if expected != actual {
        return Err(CoreError::Ui(
            "повреждён заголовок tar-архива (checksum mismatch)".into(),
        ));
    }
    Ok(())
}

fn parse_octal(field: &[u8]) -> Result<usize> {
    let s = std::str::from_utf8(field)
        .map_err(|_| CoreError::Ui("некорректное восьмеричное поле в tar".into()))?
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if s.is_empty() {
        return Ok(0);
    }
    usize::from_str_radix(s, 8)
        .map_err(|e| CoreError::Ui(format!("некорректное число '{s}' в tar: {e}")))
}

fn read_cstr(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).to_string()
}

pub fn sanitize_archive_path(raw: &str) -> Result<String> {
    let normalized = raw.replace('\\', "/");
    let stripped = normalized.trim_start_matches("./");
    if stripped.is_empty()
        || stripped.starts_with('/')
        || stripped.contains('\0')
        || stripped.contains(':')
    {
        return Err(CoreError::Ui(format!(
            "недопустимый путь в архиве: '{raw}'"
        )));
    }
    let mut parts = Vec::new();
    for seg in stripped.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(CoreError::Ui(format!(
                "path traversal в пути архива: '{raw}'"
            )));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(CoreError::Ui(format!("пустой путь в архиве: '{raw}'")));
    }
    Ok(parts.join("/"))
}

fn sanitize_id_dir(module_id: &str) -> String {
    let clean: String = module_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() || clean.starts_with('.') {
        "module".into()
    } else {
        clean
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use xiks_types::{Capability, CapabilitySet};

    #[test]
    fn ustar_tar_gz_roundtrip_handles_long_paths_and_rejects_traversal() {
        let long_path = format!(
            "modules/files/very.long.module.namespace/{}/plugin_binary.wasm",
            "nested_segment_".repeat(5)
        );
        let payload = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        let entries = vec![
            ("manifest.json".to_string(), br#"{"ok":true}"#.to_vec()),
            (long_path.clone(), payload.clone()),
        ];

        let gz = write_tar_gz(&entries, 1_700_000_000).unwrap();
        let decoded = read_tar_gz(&gz).unwrap();
        assert_eq!(decoded.get(&long_path), Some(&payload));
        assert_eq!(
            decoded.get("manifest.json"),
            Some(&br#"{"ok":true}"#.to_vec())
        );

        assert!(sanitize_archive_path("../etc/passwd").is_err());
        assert!(sanitize_archive_path("/abs/path").is_err());
    }

    #[test]
    fn module_filter_supports_inclusions_and_exclusions() {
        let all = ModuleFilter::parse("*");
        assert!(all.is_unrestricted());
        assert!(all.matches_module("example.notes", None));

        let only = ModuleFilter::parse("notes, busybox");
        assert!(only.matches_module("example.notes", None));
        assert!(only.matches_module("wasm.busybox", Some("plugins/busybox.wasm")));
        assert!(!only.matches_module("hikka.test", None));

        let excluded = ModuleFilter::parse("*, -hikka.*, !test");
        assert!(excluded.matches_module("example.notes", None));
        assert!(!excluded.matches_module("hikka.system_info", None));
        assert!(!excluded.matches_module("wasm.test", None));
    }

    #[test]
    fn backup_and_restore_cycle_preserves_selective_modules_configs_kv_and_security() {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("xiks_core_bak_test_{uniq}"));
        let plugins_a = base.join("host_a/plugins");
        let data_a = base.join("host_a/data");
        let plugins_b = base.join("host_b/plugins");
        let data_b = base.join("host_b/data");
        std::fs::create_dir_all(&plugins_a).unwrap();
        std::fs::create_dir_all(&data_a).unwrap();

        let wasm_notes = plugins_a.join("notes.wasm");
        let wasm_extra = plugins_a.join("extra.wasm");
        std::fs::write(&wasm_notes, b"\0asm\x01\0\0\0notes").unwrap();
        std::fs::write(&wasm_extra, b"\0asm\x01\0\0\0extra").unwrap();

        let storage_a = Storage::open_in_memory().unwrap();
        let mut info_a = CoreInfo {
            owner_id: 1,
            prefixes: vec![">".into()],
            plugins_dir: plugins_a.to_string_lossy().to_string(),
            data_dir: data_a.to_string_lossy().to_string(),
            ..Default::default()
        };
        storage_a.core_set("core_info", &info_a).unwrap();
        storage_a
            .config_set_raw("example.notes", "per_page", "12")
            .unwrap();
        storage_a
            .config_set_raw("wasm.extra", "enabled", "true")
            .unwrap();
        storage_a
            .kv_set_raw("example.notes", "notes_map", r#"{"milk":"oat"}"#)
            .unwrap();
        storage_a
            .kv_set_raw("wasm.extra", "cache", r#""skip""#)
            .unwrap();
        storage_a
            .set_user_level(55, xiks_types::SecurityLevel::Sudo, "friend")
            .unwrap();
        storage_a
            .upsert_module_record(&ModuleRecord {
                module_id: "example.notes".into(),
                source_kind: ModuleSourceKind::Wasm,
                location: wasm_notes.to_string_lossy().to_string(),
                enabled: true,
                granted_caps: CapabilitySet::from_caps([Capability::Storage]),
            })
            .unwrap();
        storage_a
            .upsert_module_record(&ModuleRecord {
                module_id: "wasm.extra".into(),
                source_kind: ModuleSourceKind::Wasm,
                location: wasm_extra.to_string_lossy().to_string(),
                enabled: true,
                granted_caps: CapabilitySet::all_capabilities(),
            })
            .unwrap();

        info_a.prefixes = vec![">".into()];
        let bak = create_backup(
            &storage_a,
            &info_a,
            &BackupOptions {
                sections: BackupSectionSelection::default(),
                modules: ModuleFilter::parse("example.notes"),
                scope_config_and_kv_to_filtered_modules: true,
            },
        )
        .unwrap();

        assert_eq!(bak.manifest.module_ids, vec!["example.notes".to_string()]);
        assert_eq!(bak.manifest.counts.modules, 1);
        assert_eq!(bak.manifest.counts.module_files, 1);
        assert_eq!(bak.manifest.counts.module_configs, 1);
        assert_eq!(bak.manifest.counts.kv_entries, 1);

        let inspected = inspect_backup(&bak.archive_bytes).unwrap();
        assert_eq!(inspected.manifest.owner_id, 1);

        let storage_b = Storage::open_in_memory().unwrap();
        let info_b = CoreInfo {
            owner_id: 2,
            plugins_dir: plugins_b.to_string_lossy().to_string(),
            data_dir: data_b.to_string_lossy().to_string(),
            ..Default::default()
        };
        let restored = restore_backup(
            &storage_b,
            &info_b,
            &bak.archive_bytes,
            &RestoreOptions::default(),
        )
        .unwrap();

        assert_eq!(restored.stats.modules, 1);
        assert!(plugins_b.join("notes.wasm").is_file());
        assert!(!plugins_b.join("extra.wasm").is_file());
        assert_eq!(
            storage_b
                .kv_get_raw("example.notes", "notes_map")
                .unwrap()
                .as_deref(),
            Some(r#"{"milk":"oat"}"#)
        );
        assert!(
            storage_b
                .kv_get_raw("wasm.extra", "cache")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            storage_b.user_level(55).unwrap(),
            Some(xiks_types::SecurityLevel::Sudo)
        );
        // Host B's local directories remain intact even though core_info prefixes were restored!
        let restored_info: CoreInfo = storage_b.core_get("core_info").unwrap().unwrap();
        assert_eq!(restored_info.prefixes, vec![">".to_string()]);
        assert_eq!(restored_info.plugins_dir, info_b.plugins_dir);
        assert_eq!(restored_info.owner_id, 2);

        let _ = std::fs::remove_dir_all(&base);
    }
}
