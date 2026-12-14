use crate::error::{CoreError, Result};
use crate::module_source::{is_wasm_magic, sanitize_file_name};
use cargo_metadata::{CrateType, Message, MetadataCommand, diagnostic::DiagnosticLevel};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::{Mutex, mpsc};

const WASM_TARGET_TRIPLE: &str = "wasm32-wasip2";

static BUILD_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn build_mutex() -> &'static Mutex<()> {
    BUILD_LOCK.get_or_init(|| Mutex::new(()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildStage {
    Cloning {
        url: String,
    },
    CheckingToolchain,
    DownloadingToolchain,
    InspectingManifest,
    Building {
        crate_name: Option<String>,
        compiled: usize,
    },
    Finalizing,
}

#[derive(Debug, Clone)]
pub struct BuildProgress {
    pub stage: BuildStage,
    pub message: String,
}

pub type ProgressSender = mpsc::UnboundedSender<BuildProgress>;

fn emit_progress(tx: Option<&ProgressSender>, stage: BuildStage, message: impl Into<String>) {
    if let Some(tx) = tx {
        let _ = tx.send(BuildProgress {
            stage,
            message: message.into(),
        });
    }
}

fn has_git_cli() -> bool {
    static HAS_GIT: OnceLock<bool> = OnceLock::new();
    *HAS_GIT.get_or_init(|| {
        Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

fn ensure_isolated_gitconfig(rust_root: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(rust_root)?;
    let path = rust_root.join("gitconfig");
    let content = "[credential]\n\thelper =\n[core]\n\taskPass =\n";
    if std::fs::read_to_string(&path).ok().as_deref() != Some(content) {
        std::fs::write(&path, content)?;
    }
    Ok(path)
}

fn is_ssh_git_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("ssh://") || lower.starts_with("git+ssh://") || lower.starts_with("git@")
}

#[derive(Debug, Clone)]
pub struct CargoToolchain {
    pub cargo_exe: PathBuf,
    pub rustc_exe: PathBuf,
    pub rustup_home: Option<PathBuf>,
    pub cargo_home: Option<PathBuf>,
    pub target_dir: PathBuf,
    pub gitconfig_path: PathBuf,
}

impl CargoToolchain {
    fn git_env_pairs(&self) -> Vec<(&'static str, std::ffi::OsString)> {
        let mut pairs: Vec<(&'static str, std::ffi::OsString)> = vec![
            ("GIT_TERMINAL_PROMPT", "0".into()),
            ("GCM_INTERACTIVE", "never".into()),
            ("GCM_GUI_PROMPT", "false".into()),
            ("GIT_ASKPASS", "".into()),
            ("SSH_ASKPASS", "".into()),
            ("SSH_ASKPASS_REQUIRE", "never".into()),
            (
                "GIT_CONFIG_GLOBAL",
                self.gitconfig_path.as_os_str().to_os_string(),
            ),
            ("GIT_CONFIG_COUNT", "1".into()),
            ("GIT_CONFIG_KEY_0", "credential.helper".into()),
            ("GIT_CONFIG_VALUE_0", "".into()),
        ];
        if has_git_cli() {
            pairs.push(("CARGO_NET_GIT_FETCH_WITH_CLI", "true".into()));
        }
        pairs
    }

    fn apply_env(&self, cmd: &mut Command, include_target_dir: bool) {
        if include_target_dir {
            cmd.env("CARGO_TARGET_DIR", &self.target_dir);
        }
        if let Some(rh) = &self.rustup_home {
            cmd.env("RUSTUP_HOME", rh);
        }
        if let Some(ch) = &self.cargo_home {
            cmd.env("CARGO_HOME", ch);
        }
        for (k, v) in self.git_env_pairs() {
            cmd.env(k, v);
        }
        if let Some(bin_dir) = self.cargo_exe.parent()
            && !bin_dir.as_os_str().is_empty()
        {
            let current_path = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![bin_dir.to_path_buf()];
            paths.extend(std::env::split_paths(&current_path));
            if let Ok(joined) = std::env::join_paths(paths) {
                cmd.env("PATH", joined);
            }
        }
    }

    fn apply_metadata_env(&self, meta: &mut MetadataCommand) {
        if let Some(rh) = &self.rustup_home {
            meta.env("RUSTUP_HOME", rh);
        }
        if let Some(ch) = &self.cargo_home {
            meta.env("CARGO_HOME", ch);
        }
        for (k, v) in self.git_env_pairs() {
            meta.env(k, v);
        }
    }
}

#[derive(Debug, Clone)]
pub struct BuiltWasmPlugin {
    pub package_name: String,
    pub version: String,
    pub suggested_file_name: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSourceSpec {
    pub url: String,
    pub rev: Option<String>,
    pub subdir: Option<String>,
}

/// Return true if `raw` looks like a Git clone URL or SSH Git remote.
pub fn looks_like_git_url(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() || t.chars().any(char::is_whitespace) {
        return false;
    }
    t.starts_with("git+https://")
        || t.starts_with("git+http://")
        || t.starts_with("ssh://")
        || t.starts_with("git://")
        || t.starts_with("file://")
        || t.starts_with("git@")
        || ((t.starts_with("https://") || t.starts_with("http://")) && t.ends_with(".git"))
}

/// Parse GitHub URLs like `https://github.com/owner/repo` or `https://github.com/owner/repo/tree/branch/sub`
/// into clone URL + optional branch + optional subdir.
pub fn parse_git_source_url(raw: &str) -> GitSourceSpec {
    let trimmed = raw.trim();
    let no_git_plus = trimmed.strip_prefix("git+").unwrap_or(trimmed);

    for host_prefix in ["https://github.com/", "http://github.com/"] {
        if let Some(after) = no_git_plus.strip_prefix(host_prefix) {
            let clean = after.trim_end_matches('/');
            let parts: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
            if parts.len() >= 2 {
                let owner = parts[0];
                let repo = parts[1].trim_end_matches(".git");
                if parts.len() >= 4 && parts[2] == "tree" {
                    let rev = parts[3].to_string();
                    let subdir = if parts.len() > 4 {
                        Some(parts[4..].join("/"))
                    } else {
                        None
                    };
                    return GitSourceSpec {
                        url: format!("https://github.com/{owner}/{repo}.git"),
                        rev: Some(rev),
                        subdir,
                    };
                }
                if parts.len() == 2 {
                    return GitSourceSpec {
                        url: format!("https://github.com/{owner}/{repo}.git"),
                        rev: None,
                        subdir: None,
                    };
                }
            }
        }
    }

    GitSourceSpec {
        url: no_git_plus.to_string(),
        rev: None,
        subdir: None,
    }
}

/// Return true when an HTTPS URL looks like a Git repository homepage rather than a direct raw file.
pub fn looks_like_git_repo_page(raw: &str) -> bool {
    let trimmed = raw.trim().trim_end_matches('/');
    if looks_like_git_url(trimmed) {
        return true;
    }
    for host_prefix in ["https://github.com/", "http://github.com/"] {
        if let Some(after) = trimmed.strip_prefix(host_prefix) {
            let parts: Vec<&str> = after.split('/').filter(|s| !s.is_empty()).collect();
            // `owner/repo` or `owner/repo/tree/<branch>[/subdir]` (NOT `/raw/` or `/releases/download/`).
            if parts.len() == 2 || (parts.len() >= 4 && parts[2] == "tree") {
                return true;
            }
        }
    }
    false
}

fn exe_suffix() -> &'static str {
    if cfg!(windows) { ".exe" } else { "" }
}

fn probe_rustc_has_wasm_target(
    rustc_exe: &Path,
    rustup_home: Option<&Path>,
    cargo_home: Option<&Path>,
) -> bool {
    let mut cmd = Command::new(rustc_exe);
    cmd.args(["--target", WASM_TARGET_TRIPLE, "--print", "target-libdir"]);
    if let Some(rh) = rustup_home {
        cmd.env("RUSTUP_HOME", rh);
    }
    if let Some(ch) = cargo_home {
        cmd.env("CARGO_HOME", ch);
    }
    let Ok(out) = cmd.output() else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let dir_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if dir_str.is_empty() {
        return false;
    }
    let libdir = Path::new(&dir_str);
    libdir.is_dir()
        && std::fs::read_dir(libdir)
            .ok()
            .is_some_and(|mut it| it.next().is_some())
}

fn rustup_init_spec() -> Result<(&'static str, Option<&'static str>)> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        // Use the self-contained GNU toolchain on Windows x86_64 so proc-macros compile without Visual Studio.
        ("windows", "x86_64") => Ok((
            "https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-gnu/rustup-init.exe",
            Some("x86_64-pc-windows-gnu"),
        )),
        ("windows", "aarch64") => Ok((
            "https://static.rust-lang.org/rustup/dist/aarch64-pc-windows-msvc/rustup-init.exe",
            None,
        )),
        ("linux", "x86_64") => Ok((
            "https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init",
            None,
        )),
        ("linux", "aarch64") => Ok((
            "https://static.rust-lang.org/rustup/dist/aarch64-unknown-linux-gnu/rustup-init",
            None,
        )),
        ("macos", "x86_64") => Ok((
            "https://static.rust-lang.org/rustup/dist/x86_64-apple-darwin/rustup-init",
            None,
        )),
        ("macos", "aarch64") => Ok((
            "https://static.rust-lang.org/rustup/dist/aarch64-apple-darwin/rustup-init",
            None,
        )),
        (os, arch) => Err(CoreError::Plugin {
            module_id: "rust-builder".into(),
            message: format!(
                "автоустановка Rust-тулчейна не поддерживается для {os}/{arch}; установите Rust и '{WASM_TARGET_TRIPLE}' вручную"
            ),
        }),
    }
}

/// Ensure Cargo + `wasm32-wasip2` target exist, preferring already-installed toolchains
/// and automatically bootstrapping an isolated toolchain under `<data_dir>/rust/` otherwise.
pub async fn ensure_cargo_toolchain(data_dir: &Path) -> Result<CargoToolchain> {
    ensure_cargo_toolchain_with_progress(data_dir, None).await
}

async fn ensure_cargo_toolchain_with_progress(
    data_dir: &Path,
    progress: Option<&ProgressSender>,
) -> Result<CargoToolchain> {
    emit_progress(
        progress,
        BuildStage::CheckingToolchain,
        format!("Проверяю Rust-тулчейн ({WASM_TARGET_TRIPLE})…"),
    );

    let rust_root = data_dir.join("rust");
    let rustup_home = rust_root.join("rustup");
    let cargo_home = rust_root.join("cargo");
    let target_dir = rust_root.join("target");
    std::fs::create_dir_all(&target_dir)?;
    let gitconfig_path = ensure_isolated_gitconfig(&rust_root)?;

    let suffix = exe_suffix();
    let isolated_cargo = cargo_home.join("bin").join(format!("cargo{suffix}"));
    let isolated_rustc = cargo_home.join("bin").join(format!("rustc{suffix}"));
    let isolated_rustup = cargo_home.join("bin").join(format!("rustup{suffix}"));

    if isolated_cargo.is_file()
        && probe_rustc_has_wasm_target(&isolated_rustc, Some(&rustup_home), Some(&cargo_home))
    {
        return Ok(CargoToolchain {
            cargo_exe: isolated_cargo,
            rustc_exe: isolated_rustc,
            rustup_home: Some(rustup_home),
            cargo_home: Some(cargo_home),
            target_dir,
            gitconfig_path,
        });
    }

    let force_isolated = std::env::var_os("XIKS_ISOLATED_RUST").is_some();
    if !force_isolated {
        let sys_cargo = std::env::var_os("XIKS_CARGO")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("cargo{suffix}")));
        let sys_rustc = std::env::var_os("RUSTC")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("rustc{suffix}")));
        if probe_rustc_has_wasm_target(&sys_rustc, None, None) {
            return Ok(CargoToolchain {
                cargo_exe: sys_cargo,
                rustc_exe: sys_rustc,
                rustup_home: None,
                cargo_home: None,
                target_dir,
                gitconfig_path,
            });
        }
    }

    emit_progress(
        progress,
        BuildStage::DownloadingToolchain,
        format!("Устанавливаю изолированный Rust-тулчейн ({WASM_TARGET_TRIPLE})…"),
    );

    // Bootstrap isolated rustup + stable + wasm32-wasip2 inside `data/rust/`.
    bootstrap_isolated_toolchain(
        &rust_root,
        &rustup_home,
        &cargo_home,
        &isolated_rustup,
        &isolated_cargo,
        &isolated_rustc,
        &target_dir,
        &gitconfig_path,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn bootstrap_isolated_toolchain(
    rust_root: &Path,
    rustup_home: &Path,
    cargo_home: &Path,
    isolated_rustup: &Path,
    isolated_cargo: &Path,
    isolated_rustc: &Path,
    target_dir: &Path,
    gitconfig_path: &Path,
) -> Result<CargoToolchain> {
    std::fs::create_dir_all(rust_root)?;
    std::fs::create_dir_all(rustup_home)?;
    std::fs::create_dir_all(cargo_home)?;

    let (url, default_host) = rustup_init_spec()?;
    let init_name = if cfg!(windows) {
        "rustup-init.exe"
    } else {
        "rustup-init"
    };
    let init_path = rust_root.join(init_name);

    tracing::info!(%url, path = %rust_root.display(), "bootstrapping isolated Rust toolchain for wasm32-wasip2");

    let client = reqwest::Client::builder()
        .user_agent("xiks-rust-builder/0.1")
        .build()
        .map_err(|e| CoreError::Http(e.to_string()))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| CoreError::Http(format!("не удалось скачать rustup-init: {e}")))?;
    if !resp.status().is_success() {
        return Err(CoreError::Http(format!(
            "HTTP {} при скачивании rustup-init ({url})",
            resp.status()
        )));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| CoreError::Http(format!("ошибка чтения rustup-init: {e}")))?;
    {
        let mut f = std::fs::File::create(&init_path)?;
        f.write_all(&bytes)?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&init_path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&init_path, perms)?;
    }

    let init_path_clone = init_path.clone();
    let rh = rustup_home.to_path_buf();
    let ch = cargo_home.to_path_buf();
    let ru = isolated_rustup.to_path_buf();
    let dh = default_host.map(str::to_string);

    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut cmd = Command::new(&init_path_clone);
        cmd.env("RUSTUP_HOME", &rh).env("CARGO_HOME", &ch).args([
            "-y",
            "--no-modify-path",
            "--profile",
            "minimal",
            "--default-toolchain",
            "stable",
        ]);
        if let Some(host) = &dh {
            cmd.args(["--default-host", host]);
        }
        let out = cmd.output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(CoreError::Plugin {
                module_id: "rust-builder".into(),
                message: format!("ошибка установки rustup-init: {}", stderr.trim()),
            });
        }

        let target_out = Command::new(&ru)
            .env("RUSTUP_HOME", &rh)
            .env("CARGO_HOME", &ch)
            .args(["target", "add", WASM_TARGET_TRIPLE])
            .output()?;
        if !target_out.status.success() {
            let stderr = String::from_utf8_lossy(&target_out.stderr);
            return Err(CoreError::Plugin {
                module_id: "rust-builder".into(),
                message: format!(
                    "не удалось добавить таргет {WASM_TARGET_TRIPLE}: {}",
                    stderr.trim()
                ),
            });
        }
        let _ = std::fs::remove_file(&init_path_clone);
        Ok(())
    })
    .await
    .map_err(|e| CoreError::Plugin {
        module_id: "rust-builder".into(),
        message: format!("rustup task failed: {e}"),
    })??;

    if !probe_rustc_has_wasm_target(isolated_rustc, Some(rustup_home), Some(cargo_home)) {
        return Err(CoreError::Plugin {
            module_id: "rust-builder".into(),
            message: format!(
                "изолированный тулчейн в '{}' установлен, но таргет '{WASM_TARGET_TRIPLE}' недоступен",
                rust_root.display()
            ),
        });
    }

    Ok(CargoToolchain {
        cargo_exe: isolated_cargo.to_path_buf(),
        rustc_exe: isolated_rustc.to_path_buf(),
        rustup_home: Some(rustup_home.to_path_buf()),
        cargo_home: Some(cargo_home.to_path_buf()),
        target_dir: target_dir.to_path_buf(),
        gitconfig_path: gitconfig_path.to_path_buf(),
    })
}

fn is_hex_oid(rev: &str) -> bool {
    let trimmed = rev.trim();
    trimmed.len() >= 40 && trimmed.chars().all(|c| c.is_ascii_hexdigit())
}

/// Clone a Git repository into `<dest_dir>` using pure-Rust `gix`.
pub async fn clone_repo_with_gix(url: &str, rev: Option<&str>, dest_dir: &Path) -> Result<()> {
    clone_repo_with_gix_with_progress(url, rev, dest_dir, None).await
}

/// Clone a Git repository into `<dest_dir>` using pure-Rust `gix`, streaming stage updates.
///
/// Non-SSH URLs (`https://`, `http://`, `git://`, `file://`) are cloned in isolated config mode
/// with credentials disabled so user `~/.gitconfig` rules (e.g. `insteadOf` or `credential.helper`)
/// never trigger interactive OAuth/browser prompts.
pub async fn clone_repo_with_gix_with_progress(
    url: &str,
    rev: Option<&str>,
    dest_dir: &Path,
    progress: Option<&ProgressSender>,
) -> Result<()> {
    let clean_url = url
        .trim()
        .strip_prefix("git+")
        .unwrap_or(url.trim())
        .to_string();
    let rev_owned = rev
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let dest = dest_dir.to_path_buf();
    let progress_tx = progress.cloned();

    tokio::task::spawn_blocking(move || -> Result<()> {
        let rev_hint = rev_owned
            .as_deref()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default();
        emit_progress(
            progress_tx.as_ref(),
            BuildStage::Cloning {
                url: clean_url.clone(),
            },
            format!("Клонирую Git-репозиторий {clean_url}{rev_hint}…"),
        );

        if dest.exists() {
            std::fs::remove_dir_all(&dest)?;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let interrupt = AtomicBool::new(false);
        let mut prepare = if is_ssh_git_url(&clean_url) {
            gix::prepare_clone(clean_url.as_str(), &dest)
        } else {
            gix::clone::PrepareFetch::new(
                clean_url.as_str(),
                &dest,
                gix::create::Kind::WithWorktree,
                Default::default(),
                gix::open::Options::isolated(),
            )
            .map(|prep| {
                prep.configure_connection(|conn| {
                    conn.set_credentials(|_| Ok(None));
                    Ok(())
                })
            })
        }
        .map_err(|e| CoreError::Plugin {
            module_id: "rust-builder".into(),
            message: format!("ошибка подготовки git-клонирования '{clean_url}': {e}"),
        })?;

        if let Some(ref r) = rev_owned {
            if is_hex_oid(r) {
                prepare =
                    prepare
                        .with_revision(Some(r.as_str()))
                        .map_err(|e| CoreError::Plugin {
                            module_id: "rust-builder".into(),
                            message: format!("некорректная git-ревизия '{r}': {e}"),
                        })?;
            } else {
                prepare = prepare
                    .with_ref_name(Some(r.as_str()))
                    .map_err(|e| CoreError::Plugin {
                        module_id: "rust-builder".into(),
                        message: format!("некорректное имя ветки/тега '{r}': {e}"),
                    })?
                    .with_shallow(gix::remote::fetch::Shallow::DepthAtRemote(
                        NonZeroU32::new(1).expect("non-zero"),
                    ));
            }
        } else {
            prepare = prepare.with_shallow(gix::remote::fetch::Shallow::DepthAtRemote(
                NonZeroU32::new(1).expect("non-zero"),
            ));
        }

        let (mut checkout, _fetch_outcome) = prepare
            .fetch_then_checkout(gix::progress::Discard, &interrupt)
            .map_err(|e| CoreError::Plugin {
                module_id: "rust-builder".into(),
                message: format!("не удалось склонировать '{clean_url}': {e}"),
            })?;
        let (_repo, _checkout_outcome) = checkout
            .main_worktree(gix::progress::Discard, &interrupt)
            .map_err(|e| CoreError::Plugin {
                module_id: "rust-builder".into(),
                message: format!("не удалось распаковать рабочую копию '{clean_url}': {e}"),
            })?;
        Ok(())
    })
    .await
    .map_err(|e| CoreError::Plugin {
        module_id: "rust-builder".into(),
        message: format!("git clone task failed: {e}"),
    })?
}

fn safe_subdir(base: &Path, subdir: Option<&str>) -> Result<PathBuf> {
    let Some(raw) = subdir.map(str::trim).filter(|s| !s.is_empty() && *s != ".") else {
        return Ok(base.to_path_buf());
    };
    let mut joined = base.to_path_buf();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(p) => joined.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(CoreError::Plugin {
                    module_id: "rust-builder".into(),
                    message: format!("небезопасный путь subdir: '{raw}'"),
                });
            }
        }
    }
    Ok(joined)
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn is_workspace_boundary_error(msg: &str) -> bool {
    msg.contains("believes it's in a workspace")
}

fn copy_dir_filtered(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" || name == "target" {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        let ftype = entry.file_type()?;
        if ftype.is_dir() {
            copy_dir_filtered(&src_path, &dst_path)?;
        } else if ftype.is_file() {
            std::fs::copy(&src_path, &dst_path)?;
        } else if src_path.is_dir() {
            copy_dir_filtered(&src_path, &dst_path)?;
        } else if src_path.is_file() {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

fn isolate_crate_in_temp(
    repo_root: &Path,
    crate_dir: &Path,
) -> Result<(TempDirGuard, PathBuf, PathBuf)> {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let canon_root = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let canon_crate = std::fs::canonicalize(crate_dir).unwrap_or_else(|_| crate_dir.to_path_buf());
    let rel_crate = canon_crate
        .strip_prefix(&canon_root)
        .unwrap_or(Path::new(""));

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_root = std::env::temp_dir().join(format!(
        "xiks_ws_iso_{}_{}_{}",
        std::process::id(),
        nanos,
        seq
    ));
    let guard = TempDirGuard(staging_root.clone());
    copy_dir_filtered(&canon_root, &staging_root)?;

    let staged_crate = if rel_crate.as_os_str().is_empty() {
        staging_root
    } else {
        staging_root.join(rel_crate)
    };
    let staged_manifest = staged_crate.join("Cargo.toml");
    let raw = std::fs::read_to_string(&staged_manifest)?;
    let has_ws = raw.lines().any(|line| {
        let trimmed = line.trim();
        trimmed == "[workspace]" || trimmed.starts_with("[workspace.")
    });
    if !has_ws {
        let mut updated = raw;
        if !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str("\n[workspace]\n");
        std::fs::write(&staged_manifest, updated)?;
    }

    Ok((guard, staged_crate, staged_manifest))
}

/// Inspect a local Cargo directory via `cargo_metadata` and compile its `cdylib` crate
/// into a `wasm32-wasip2` release component.
pub async fn build_wasm_from_dir(
    data_dir: &Path,
    repo_root: &Path,
    subdir: Option<&str>,
    package_name: Option<&str>,
) -> Result<BuiltWasmPlugin> {
    build_wasm_from_dir_with_progress(data_dir, repo_root, subdir, package_name, None).await
}

/// Inspect a local Cargo directory via `cargo_metadata` and compile its `cdylib` crate
/// into a `wasm32-wasip2` release component, streaming build stage progress updates.
pub async fn build_wasm_from_dir_with_progress(
    data_dir: &Path,
    repo_root: &Path,
    subdir: Option<&str>,
    package_name: Option<&str>,
    progress: Option<&ProgressSender>,
) -> Result<BuiltWasmPlugin> {
    let _guard = match build_mutex().try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            emit_progress(
                progress,
                BuildStage::CheckingToolchain,
                "Ожидание завершения другой сборки…",
            );
            build_mutex().lock().await
        }
    };
    let toolchain = ensure_cargo_toolchain_with_progress(data_dir, progress).await?;
    let repo_root_owned = repo_root.to_path_buf();
    let crate_dir = safe_subdir(&repo_root_owned, subdir)?;
    let manifest_path = crate_dir.join("Cargo.toml");
    if !manifest_path.is_file() {
        return Err(CoreError::Plugin {
            module_id: "rust-builder".into(),
            message: format!("Cargo.toml не найден в '{}'", crate_dir.display()),
        });
    }

    let pkg_filter = package_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let progress_tx = progress.cloned();

    tokio::task::spawn_blocking(move || -> Result<BuiltWasmPlugin> {
        emit_progress(
            progress_tx.as_ref(),
            BuildStage::InspectingManifest,
            "Анализирую Cargo.toml и таргеты…",
        );

        let run_meta = |manifest: &Path| {
            let mut meta_cmd = MetadataCommand::new();
            meta_cmd
                .cargo_path(&toolchain.cargo_exe)
                .manifest_path(manifest)
                .no_deps();
            toolchain.apply_metadata_env(&mut meta_cmd);
            meta_cmd.exec()
        };

        let mut _staging_guard: Option<TempDirGuard> = None;
        let (metadata, effective_crate_dir) = match run_meta(&manifest_path) {
            Ok(meta) => (meta, crate_dir.clone()),
            Err(first_err) if is_workspace_boundary_error(&first_err.to_string()) => {
                let (guard, staged_crate, staged_manifest) =
                    isolate_crate_in_temp(&repo_root_owned, &crate_dir)?;
                _staging_guard = Some(guard);
                let meta = run_meta(&staged_manifest).map_err(|e| CoreError::Plugin {
                    module_id: "rust-builder".into(),
                    message: format!(
                        "cargo metadata failed for isolated '{}': {e}",
                        staged_manifest.display()
                    ),
                })?;
                (meta, staged_crate)
            }
            Err(err) => {
                return Err(CoreError::Plugin {
                    module_id: "rust-builder".into(),
                    message: format!(
                        "cargo metadata failed for '{}': {err}",
                        manifest_path.display()
                    ),
                });
            }
        };

        let canon_dir =
            std::fs::canonicalize(&effective_crate_dir).unwrap_or(effective_crate_dir);
        let has_cdylib = |pkg: &cargo_metadata::Package| {
            pkg.targets.iter().any(|t| {
                t.is_cdylib()
                    || t.crate_types.contains(&CrateType::CDyLib)
            })
        };

        let target_pkg = if let Some(ref want) = pkg_filter {
            metadata
                .packages
                .iter()
                .find(|p| p.name.as_str() == want && has_cdylib(p))
                .ok_or_else(|| CoreError::Plugin {
                    module_id: "rust-builder".into(),
                    message: format!("пакет '{want}' с cdylib-таргетом не найден в репозитории"),
                })?
        } else if let Some(root) = metadata.root_package().filter(|p| has_cdylib(p)) {
            root
        } else {
            let candidates: Vec<&cargo_metadata::Package> = metadata
                .packages
                .iter()
                .filter(|p| {
                    has_cdylib(p) && {
                        let p_dir = p.manifest_path.as_std_path().parent().unwrap_or(Path::new(""));
                        let p_canon = std::fs::canonicalize(p_dir).unwrap_or_else(|_| p_dir.to_path_buf());
                        p_canon.starts_with(&canon_dir)
                    }
                })
                .collect();
            match candidates.len() {
                0 => {
                    return Err(CoreError::Plugin {
                        module_id: "rust-builder".into(),
                        message: "в репозитории не найден crate-type = [\"cdylib\"] для WASM-плагина".into(),
                    });
                }
                1 => candidates[0],
                _ => {
                    let names: Vec<&str> = candidates.iter().map(|p| p.name.as_str()).collect();
                    return Err(CoreError::Plugin {
                        module_id: "rust-builder".into(),
                        message: format!(
                            "найдено несколько cdylib-крейтов ({}); укажите поле \"package\" в xiks-repo.json",
                            names.join(", ")
                        ),
                    });
                }
            }
        };

        let pkg_name = target_pkg.name.to_string();
        let pkg_version = target_pkg.version.to_string();

        emit_progress(
            progress_tx.as_ref(),
            BuildStage::Building {
                crate_name: None,
                compiled: 0,
            },
            format!("Запускаю cargo build ({pkg_name} v{pkg_version}, {WASM_TARGET_TRIPLE})…"),
        );

        let mut build_cmd = Command::new(&toolchain.cargo_exe);
        toolchain.apply_env(&mut build_cmd, true);
        build_cmd
            .args([
                "build",
                "--manifest-path",
                target_pkg.manifest_path.as_str(),
                "--target",
                WASM_TARGET_TRIPLE,
                "--release",
                "--message-format=json",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = build_cmd.spawn()?;
        let stdout = child.stdout.take().expect("piped cargo stdout");
        let stderr = child.stderr.take().expect("piped cargo stderr");
        let compiled_counter = AtomicUsize::new(0);
        let target_pkg_id = target_pkg.id.clone();

        let (wasm_path, errors, stderr_tail) = std::thread::scope(|scope| {
            let compiled_ref = &compiled_counter;
            let progress_ref = progress_tx.as_ref();
            let stderr_handle = scope.spawn(move || {
                let mut tail: VecDeque<String> = VecDeque::with_capacity(24);
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        if tail.len() >= 24 {
                            tail.pop_front();
                        }
                        tail.push_back(trimmed.to_string());

                        if trimmed.starts_with("Updating ")
                            || trimmed.starts_with("Fetching ")
                            || trimmed.starts_with("Downloading ")
                            || trimmed.starts_with("Downloaded ")
                            || trimmed.starts_with("Locking ")
                            || trimmed.starts_with("Blocking ")
                        {
                            let compiled = compiled_ref.load(Ordering::Relaxed);
                            emit_progress(
                                progress_ref,
                                BuildStage::Building {
                                    crate_name: None,
                                    compiled,
                                },
                                trimmed.to_string(),
                            );
                        }
                    }
                    line.clear();
                }
                tail.into_iter().collect::<Vec<_>>()
            });

            let mut wasm_path: Option<PathBuf> = None;
            let mut errors: Vec<String> = Vec::new();
            for msg in Message::parse_stream(BufReader::new(stdout)) {
                let Ok(msg) = msg else { continue };
                match msg {
                    Message::CompilerArtifact(art) => {
                        let compiled = compiled_ref.fetch_add(1, Ordering::Relaxed) + 1;
                        let crate_name = art.target.name.clone();
                        emit_progress(
                            progress_ref,
                            BuildStage::Building {
                                crate_name: Some(crate_name.clone()),
                                compiled,
                            },
                            format!("Компиляция крейта {crate_name} ({compiled})…"),
                        );
                        if art.package_id == target_pkg_id
                            && (art.target.is_cdylib()
                                || art.target.crate_types.contains(&CrateType::CDyLib))
                            && let Some(found) = art
                                .filenames
                                .iter()
                                .find(|f| f.as_str().to_ascii_lowercase().ends_with(".wasm"))
                        {
                            wasm_path = Some(found.as_std_path().to_path_buf());
                        }
                    }
                    Message::CompilerMessage(cmsg) => {
                        if matches!(
                            cmsg.message.level,
                            DiagnosticLevel::Error | DiagnosticLevel::Ice
                        ) {
                            errors.push(cmsg.message.message);
                        }
                    }
                    _ => {}
                }
            }

            let tail = stderr_handle.join().unwrap_or_default();
            (wasm_path, errors, tail)
        });

        let status = child.wait()?;
        if !status.success() {
            let detail = if !errors.is_empty() {
                errors.into_iter().take(4).collect::<Vec<_>>().join("\n")
            } else {
                let tail_start = stderr_tail.len().saturating_sub(6);
                stderr_tail[tail_start..].join("\n")
            };
            return Err(CoreError::Plugin {
                module_id: pkg_name,
                message: format!("ошибка сборки wasm32-wasip2: {detail}"),
            });
        }

        emit_progress(
            progress_tx.as_ref(),
            BuildStage::Finalizing,
            format!("Проверяю собранный WASM-артефакт {pkg_name}…"),
        );

        let built_path = wasm_path.ok_or_else(|| CoreError::Plugin {
            module_id: pkg_name.clone(),
            message: "cargo build завершился без .wasm-артефакта".into(),
        })?;
        let bytes = std::fs::read(&built_path)?;
        if !is_wasm_magic(&bytes) {
            return Err(CoreError::Plugin {
                module_id: pkg_name,
                message: format!("артефакт '{}' не является валидным .wasm", built_path.display()),
            });
        }

        let raw_fname = built_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&pkg_name);
        let suggested_file_name = sanitize_file_name(raw_fname, Some(".wasm"), "plugin");

        Ok(BuiltWasmPlugin {
            package_name: pkg_name,
            version: pkg_version,
            suggested_file_name,
            bytes,
        })
    })
    .await
    .map_err(|e| CoreError::Plugin {
        module_id: "rust-builder".into(),
        message: format!("cargo build task failed: {e}"),
    })?
}

/// Clone (if `source` is a Git URL) or open (if `source` is a local path) and build a `wasm32-wasip2` plugin.
pub async fn clone_and_build_wasm(
    data_dir: &Path,
    source: &str,
    rev: Option<&str>,
    subdir: Option<&str>,
    package_name: Option<&str>,
) -> Result<BuiltWasmPlugin> {
    clone_and_build_wasm_with_progress(data_dir, source, rev, subdir, package_name, None).await
}

/// Clone (if `source` is a Git URL) or open (if `source` is a local path) and build a `wasm32-wasip2` plugin,
/// streaming step-by-step progress events into `progress`.
pub async fn clone_and_build_wasm_with_progress(
    data_dir: &Path,
    source: &str,
    rev: Option<&str>,
    subdir: Option<&str>,
    package_name: Option<&str>,
    progress: Option<&ProgressSender>,
) -> Result<BuiltWasmPlugin> {
    let trimmed = source.trim();
    let local_candidate = Path::new(trimmed);
    if !looks_like_git_url(trimmed)
        && !looks_like_git_repo_page(trimmed)
        && local_candidate.exists()
    {
        return build_wasm_from_dir_with_progress(
            data_dir,
            local_candidate,
            subdir,
            package_name,
            progress,
        )
        .await;
    }

    let parsed = parse_git_source_url(trimmed);
    let effective_rev = rev
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(parsed.rev);
    let effective_subdir = subdir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(parsed.subdir);

    let mut hasher = Sha256::new();
    hasher.update(parsed.url.as_bytes());
    if let Some(r) = &effective_rev {
        hasher.update(b"@");
        hasher.update(r.as_bytes());
    }
    let key: String = hasher
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    let checkout_dir = data_dir.join("rust").join("src").join(key);

    clone_repo_with_gix_with_progress(
        &parsed.url,
        effective_rev.as_deref(),
        &checkout_dir,
        progress,
    )
    .await?;
    build_wasm_from_dir_with_progress(
        data_dir,
        &checkout_dir,
        effective_subdir.as_deref(),
        package_name,
        progress,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_file_url(path: &Path) -> String {
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let s = abs.to_string_lossy().replace('\\', "/");
        let clean = s.strip_prefix("//?/").unwrap_or(&s);
        if clean.starts_with('/') {
            format!("file://{clean}")
        } else {
            format!("file:///{clean}")
        }
    }

    #[test]
    fn parses_git_and_github_source_urls() {
        assert!(looks_like_git_url("https://github.com/org/mod.git"));
        assert!(looks_like_git_url("git+https://github.com/org/mod"));
        assert!(looks_like_git_url("ssh://git@github.com/org/mod.git"));
        assert!(!looks_like_git_url("plugins/busybox"));

        assert!(looks_like_git_repo_page("https://github.com/org/xiks-mod"));
        assert!(looks_like_git_repo_page(
            "https://github.com/org/xiks-repo/tree/dev/plugins/busybox"
        ));
        assert!(!looks_like_git_repo_page(
            "https://raw.githubusercontent.com/org/xiks-repo/main/mod.wasm"
        ));

        let parsed = parse_git_source_url("https://github.com/org/repo/tree/v2/sub/crate");
        assert_eq!(parsed.url, "https://github.com/org/repo.git");
        assert_eq!(parsed.rev.as_deref(), Some("v2"));
        assert_eq!(parsed.subdir.as_deref(), Some("sub/crate"));
    }

    #[tokio::test]
    async fn gix_clones_file_repo_and_cargo_metadata_builds_wasm() {
        let has_git = Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_git {
            eprintln!("skipping git clone smoke test: git CLI not found to seed fixture repo");
            return;
        }

        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("xiks_gix_build_{uniq}"));
        let origin_dir = base.join("origin_repo");
        let data_dir = base.join("data");
        std::fs::create_dir_all(origin_dir.join("plugins/hello/src")).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        std::fs::write(
            origin_dir.join("plugins/hello/Cargo.toml"),
            "[package]\nname = \"git_hello_mod\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n",
        )
        .unwrap();
        std::fs::write(
            origin_dir.join("plugins/hello/src/lib.rs"),
            "#[unsafe(no_mangle)]\npub extern \"C\" fn hello() -> i32 { 7 }\n",
        )
        .unwrap();

        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(&origin_dir)
                .args(args)
                .output()
                .expect("git command");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Tester"]);
        run_git(&["config", "commit.gpgsign", "false"]);
        run_git(&["add", "."]);
        run_git(&["commit", "--no-gpg-sign", "-m", "initial"]);

        let git_url = to_file_url(&origin_dir);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let built = clone_and_build_wasm_with_progress(
            &data_dir,
            &git_url,
            Some("main"),
            Some("plugins/hello"),
            None,
            Some(&tx),
        )
        .await
        .unwrap();
        drop(tx);

        let mut stages = Vec::new();
        while let Some(ev) = rx.recv().await {
            stages.push(ev.stage);
        }
        assert!(
            stages
                .iter()
                .any(|s| matches!(s, BuildStage::Cloning { .. }))
        );
        assert!(stages.contains(&BuildStage::CheckingToolchain));
        assert!(stages.contains(&BuildStage::InspectingManifest));
        assert!(
            stages
                .iter()
                .any(|s| matches!(s, BuildStage::Building { .. }))
        );
        assert!(stages.contains(&BuildStage::Finalizing));

        let gitconfig_path = data_dir.join("rust").join("gitconfig");
        assert!(gitconfig_path.is_file());
        let cfg_text = std::fs::read_to_string(&gitconfig_path).unwrap();
        assert!(cfg_text.contains("[credential]\n\thelper ="));

        let mut check_cmd = Command::new("cargo");
        let toolchain = ensure_cargo_toolchain(&data_dir).await.unwrap();
        let pairs = toolchain.git_env_pairs();
        assert!(
            pairs
                .iter()
                .any(|(k, v)| *k == "GIT_TERMINAL_PROMPT" && v == "0")
        );
        assert!(
            pairs
                .iter()
                .any(|(k, v)| *k == "GCM_INTERACTIVE" && v == "never")
        );
        assert!(
            pairs
                .iter()
                .any(|(k, v)| *k == "GIT_CONFIG_GLOBAL" && Path::new(v) == gitconfig_path)
        );
        toolchain.apply_env(&mut check_cmd, true);

        assert_eq!(built.package_name, "git_hello_mod");
        assert_eq!(built.version, "0.1.0");
        assert_eq!(built.suggested_file_name, "git_hello_mod.wasm");
        assert!(is_wasm_magic(&built.bytes));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn builds_crate_trapped_inside_unrelated_parent_workspace() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("xiks_parent_ws_trap_{uniq}"));
        let ws_root = base.join("outer_workspace");
        let member_dir = ws_root.join("crates/existing");
        let trapped_data = ws_root.join("runtime_data");
        let trapped_plugin = trapped_data.join("rust/src/trapped_hash");

        std::fs::create_dir_all(member_dir.join("src")).unwrap();
        std::fs::create_dir_all(trapped_plugin.join("src")).unwrap();

        std::fs::write(
            ws_root.join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = [\"crates/existing\"]\n",
        )
        .unwrap();
        std::fs::write(
            member_dir.join("Cargo.toml"),
            "[package]\nname = \"existing\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(member_dir.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

        let original_manifest = "[package]\nname = \"trapped_mod\"\nversion = \"0.2.0\"\nedition = \"2024\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n";
        std::fs::write(trapped_plugin.join("Cargo.toml"), original_manifest).unwrap();
        std::fs::write(
            trapped_plugin.join("src/lib.rs"),
            "#[unsafe(no_mangle)]\npub extern \"C\" fn trapped_ok() -> i32 { 9 }\n",
        )
        .unwrap();

        let built = build_wasm_from_dir(&trapped_data, &trapped_plugin, None, None)
            .await
            .unwrap();
        assert_eq!(built.package_name, "trapped_mod");
        assert_eq!(built.version, "0.2.0");
        assert_eq!(built.suggested_file_name, "trapped_mod.wasm");
        assert!(is_wasm_magic(&built.bytes));
        // Original plugin manifest must remain untouched when isolating in temp.
        assert_eq!(
            std::fs::read_to_string(trapped_plugin.join("Cargo.toml")).unwrap(),
            original_manifest
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
