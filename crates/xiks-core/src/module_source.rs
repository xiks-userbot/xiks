use crate::error::{CoreError, Result};
use crate::plugin::{HostBridge, HttpRequest};
use std::path::{Path, PathBuf};
use xiks_types::{CommandInvocation, DownloadedMedia, IncomingMessage};

/// Maximum attachment or HTTP module payload size accepted by installers (32 MiB).
pub const MAX_MODULE_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;

/// Resolved origin of a module or snippet passed via path, URL, reply attachment, or reply text.
#[derive(Debug, Clone)]
pub enum ResolvedCommandSource {
    LocalPath(String),
    Url(String),
    Media(DownloadedMedia),
    ReplyText(String),
}

/// Return true if `raw` is a single-line HTTP/HTTPS URL.
pub fn looks_like_http_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.contains(char::is_whitespace)
        && (trimmed.starts_with("https://") || trimmed.starts_with("http://"))
}

/// Strip surrounding Markdown triple-backtick code fences (e.g. ```` ```python ... ``` ````).
pub fn strip_code_fence(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest
            .split_once('\n')
            .map(|(_, body)| body)
            .unwrap_or(rest)
            .trim_start_matches(['\r', '\n']);
        let without_close = if let Some(stripped) = after_lang.trim_end().strip_suffix("```") {
            stripped
        } else {
            after_lang
        };
        return without_close.trim().to_string();
    }
    if trimmed.starts_with('`')
        && trimmed.ends_with('`')
        && trimmed.len() >= 2
        && !trimmed[1..trimmed.len() - 1].contains('`')
    {
        return trimmed[1..trimmed.len() - 1].trim().to_string();
    }
    trimmed.to_string()
}

/// Return true if `bytes` start with the standard WebAssembly binary magic (`\0asm`).
pub fn is_wasm_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes[0..4] == [0x00, 0x61, 0x73, 0x6d]
}

/// Case-insensitive extension suffix check.
pub fn has_extension(name: &str, ext_with_dot: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.ends_with(&ext_with_dot.to_ascii_lowercase())
}

/// Heuristic check whether pasted text looks like Python/Hikka/Pyrogram module source.
pub fn looks_like_python_module(raw: &str) -> bool {
    let clean = strip_code_fence(raw);
    if clean.is_empty() {
        return false;
    }
    let signals = [
        "class ",
        "def ",
        "async def ",
        "import ",
        "from ",
        "@loader",
        "# meta",
        "# requires:",
        "loader.Module",
    ];
    signals.iter().any(|sig| clean.contains(sig))
}

/// Extract a boolean flag from CLI tokens and return the remaining positional arguments.
pub fn extract_flag_and_args(args: &[String], flags: &[&str]) -> (bool, Vec<String>) {
    let mut matched = false;
    let mut rest = Vec::with_capacity(args.len());
    for arg in args {
        if flags.iter().any(|f| arg == f) {
            matched = true;
        } else {
            rest.push(arg.clone());
        }
    }
    (matched, rest)
}

/// Extract `-f` / `--force` from both parsed `CommandInvocation::flags` and fallback raw `args`.
pub fn extract_force_and_args(inv: &CommandInvocation) -> (bool, Vec<String>) {
    let (raw_flag, positional) = extract_flag_and_args(&inv.args, &["-f", "--force"]);
    let force = raw_flag || inv.has_flag("force") || inv.has_flag("f");
    (force, positional)
}

/// Sanitize a filename (basename only) and ensure optional expected extension (`.wasm`/`.py`).
pub fn sanitize_file_name(raw: &str, expected_ext: Option<&str>, fallback_stem: &str) -> String {
    let base = Path::new(raw.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim_matches(['"', '\'', ' ']);

    let mut cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();

    while cleaned.starts_with('.') {
        cleaned.remove(0);
    }
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        cleaned = fallback_stem.to_string();
    }
    if let Some(ext) = expected_ext
        && !has_extension(&cleaned, ext)
    {
        if let Some((stem, _)) = cleaned.rsplit_once('.')
            && !stem.is_empty()
        {
            cleaned = format!("{stem}{ext}");
        } else {
            cleaned.push_str(ext);
        }
    }
    if cleaned.len() > 80 {
        if let Some(ext) = expected_ext {
            let max_stem = 80usize.saturating_sub(ext.len());
            let stem = cleaned.trim_end_matches(ext);
            let cut: String = stem.chars().take(max_stem).collect();
            return format!("{cut}{ext}");
        }
        cleaned = cleaned.chars().take(80).collect();
    }
    cleaned
}

/// Derive a clean snake_case module filename stem from Python module headers/class names.
pub fn derive_python_stem(code: &str, fallback: &str) -> String {
    for line in code.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("class ")
            .and_then(|s| s.split(['(', ':']).next())
        {
            let class_name = rest.trim().trim_end_matches("Mod");
            if !class_name.is_empty() {
                let snake = camel_to_snake(class_name);
                if !snake.is_empty() {
                    return sanitize_file_name(&snake, None, fallback);
                }
            }
        }
        if let Some(lower_line) = trimmed.to_ascii_lowercase().strip_prefix("# meta name:") {
            let stem = lower_line.trim();
            if !stem.is_empty() {
                return sanitize_file_name(stem, None, fallback);
            }
        }
    }
    sanitize_file_name(fallback, None, "pasted_mod")
}

fn camel_to_snake(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 4);
    for (idx, ch) in input.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if idx > 0 && !out.ends_with('_') {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

/// Extract a trailing filename component from an HTTP(S) URL if present.
pub fn file_name_from_url(url: &str) -> Option<String> {
    let without_frag = url.split('#').next().unwrap_or(url);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    let last = without_query.rsplit('/').next()?.trim();
    if last.is_empty() || !last.contains('.') {
        return None;
    }
    Some(last.to_string())
}

fn parse_content_disposition_filename(headers: &[(String, String)]) -> Option<String> {
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-disposition") {
            for part in v.split(';') {
                let trimmed = part.trim();
                if let Some(rest) = trimmed
                    .strip_prefix("filename=")
                    .or_else(|| trimmed.strip_prefix("FILENAME="))
                {
                    let clean = rest.trim_matches(['"', '\'', ' ']);
                    if !clean.is_empty() {
                        return Some(clean.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Write bytes into `plugins_dir/<file_name>`, refusing silent overwrites unless identical or `force`.
pub fn save_module_bytes(
    plugins_dir: &str,
    file_name: &str,
    bytes: &[u8],
    force: bool,
) -> Result<PathBuf> {
    let dir = if plugins_dir.trim().is_empty() {
        Path::new("plugins")
    } else {
        Path::new(plugins_dir)
    };
    std::fs::create_dir_all(dir).map_err(|e| {
        CoreError::Io(std::io::Error::new(
            e.kind(),
            format!("cannot create plugins dir '{}': {e}", dir.display()),
        ))
    })?;

    let safe_name = sanitize_file_name(file_name, None, "downloaded_module");
    let target = dir.join(&safe_name);
    if target.exists() && !force {
        if let Ok(existing) = std::fs::read(&target)
            && existing == bytes
        {
            return Ok(target);
        }
        return Err(CoreError::Plugin {
            module_id: safe_name,
            message: format!(
                "файл '{}' уже существует (передайте -f / --force для перезаписи)",
                target.display()
            ),
        });
    }
    std::fs::write(&target, bytes)?;
    Ok(target)
}

/// Download raw bytes and optional header filename via `HostBridge::http_fetch`.
pub async fn fetch_http_bytes(host: &HostBridge, url: &str) -> Result<(Vec<u8>, Option<String>)> {
    let resp = host
        .http_fetch(HttpRequest {
            url: url.to_string(),
            method: "GET".to_string(),
            headers: vec![("User-Agent".into(), "xiks/0.1".into())],
            body: None,
            timeout_ms: Some(30_000),
        })
        .await?;
    if !(200..300).contains(&resp.status) {
        return Err(CoreError::Http(format!(
            "HTTP {} при скачивании '{url}'",
            resp.status
        )));
    }
    if resp.body.len() > MAX_MODULE_DOWNLOAD_BYTES {
        return Err(CoreError::Http(format!(
            "ответ слишком большой ({} байт, лимит {MAX_MODULE_DOWNLOAD_BYTES})",
            resp.body.len()
        )));
    }
    let header_name = parse_content_disposition_filename(&resp.headers);
    let url_name = file_name_from_url(url);
    Ok((resp.body, header_name.or(url_name)))
}

/// Resolve an installation source from an explicit argument, a reply attachment/text,
/// or a document attached directly to the command message itself (caption command).
pub async fn resolve_command_source(
    host: &HostBridge,
    msg: &IncomingMessage,
    explicit_arg: Option<&str>,
) -> Result<Option<ResolvedCommandSource>> {
    if let Some(arg) = explicit_arg.map(str::trim).filter(|s| !s.is_empty()) {
        if looks_like_http_url(arg) || crate::rust_builder::looks_like_git_url(arg) {
            return Ok(Some(ResolvedCommandSource::Url(arg.to_string())));
        }
        return Ok(Some(ResolvedCommandSource::LocalPath(arg.to_string())));
    }

    if let Some(reply_id) = msg.reply_to_msg_id {
        if let Some(media) = host.telegram_download_media(msg.chat_id, reply_id).await? {
            return Ok(Some(ResolvedCommandSource::Media(media)));
        }
        let fetched = host.telegram_get_messages(msg.chat_id, &[reply_id]).await?;
        if let Some(Some(replied)) = fetched.into_iter().next() {
            let text = replied.text.trim();
            if !text.is_empty() {
                if looks_like_http_url(text) || crate::rust_builder::looks_like_git_url(text) {
                    return Ok(Some(ResolvedCommandSource::Url(text.to_string())));
                }
                return Ok(Some(ResolvedCommandSource::ReplyText(replied.text)));
            }
        }
    }

    // Fallback: user sent a file with `.loadmod` / `.pycompat` in its caption.
    if let Some(media) = host
        .telegram_download_media(msg.chat_id, msg.message_id)
        .await?
    {
        return Ok(Some(ResolvedCommandSource::Media(media)));
    }

    Ok(None)
}
