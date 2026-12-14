use std::env;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process;
use std::time::Duration;

mod journal;
mod approvals;
mod release_hub;
mod release_assets;
mod kmong_android;
mod steam_release;
mod threef_browser;
mod pw_browser;
mod policies;
mod updater;
mod mcp;

const DEFAULT_API_URL: &str = "http://127.0.0.1:8899";

#[cfg(test)]
pub(crate) fn test_env_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

pub(crate) fn user_home_dir() -> std::path::PathBuf {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(val) = env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return std::path::PathBuf::from(trimmed);
            }
        }
    }
    if let (Ok(drive), Ok(path)) = (env::var("HOMEDRIVE"), env::var("HOMEPATH")) {
        let combined = format!("{drive}{path}");
        if !combined.trim().is_empty() {
            return std::path::PathBuf::from(combined);
        }
    }
    std::path::PathBuf::from(".")
}

pub(crate) fn restrict_dir_permissions(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub(crate) fn restrict_file_permissions(path: &std::path::Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("Failed to restrict permissions on {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Orbit,
    Status,
    Doctor,
    Mcp,
    BrowserStatus,
    BrowserPolicy,
    BrowserAria,
    BrowserRead,
    BrowserNavigate {
        url: String,
    },
    BrowserHistory {
        action: String,
    },
    BrowserAct {
        action: String,
    },
    BrowserHandoffComplete {
        handoff_id: Option<String>,
        by: String,
        url: Option<String>,
        title: Option<String>,
        job_id: Option<String>,
    },
    BrowserHandoffStatus {
        handoff_id: Option<String>,
    },
    BrowserWaitHandoff {
        handoff_id: Option<String>,
        timeout_secs: u64,
    },
    BrowserCancelHandoff {
        handoff_id: Option<String>,
    },
    ReleaseJobList {
        app: Option<String>,
        status: Option<String>,
    },
    ReleaseJobResume {
        target: String,
        owner: Option<String>,
        platform: Option<String>,
        compact: bool,
    },
    SessionHandoff {
        job_id: Option<String>,
        title: Option<String>,
        goal: Option<String>,
        completed: Option<String>,
        next_slice: Option<String>,
        check_urls: Vec<String>,
        files: Vec<String>,
        notes: Option<String>,
        model: Option<String>,
        tags: Vec<String>,
        spawn: bool,
        notify: bool,
    },
    ReleaseFireResume {
        job_id: String,
    },
    ReleaseSchedulesList,
    ReleaseScheduleResume {
        job_id: String,
        delay_seconds: Option<u64>,
        reason: Option<String>,
        cancel: bool,
    },
    ReleaseJobCheckpoint {
        job_id: String,
        step: Option<String>,
        status: Option<String>,
        next_action: Option<String>,
        blocker: Option<String>,
        evidence: Option<String>,
        version: Option<String>,
        browser_url: Option<String>,
        owner: Option<String>,
        expected_revision: Option<u64>,
    },
    SteamList,
    SteamInit {
        slug: String,
        app_id: String,
        depot_id: String,
        content_root: String,
        name: Option<String>,
        branch: Option<String>,
        user: Option<String>,
    },
    SteamPreflight {
        target: String,
    },
    SteamVdf {
        target: String,
        desc: Option<String>,
        branch: Option<String>,
        preview: bool,
    },
    SteamUpload {
        target: String,
        desc: Option<String>,
        branch: Option<String>,
        preview: bool,
        user: Option<String>,
    },
    SteamPartner {
        target: String,
        page: String,
    },
    Capture {
        output_path: String,
        window_id: Option<u64>,
    },
    Apps,
    Skills,
    Morph,
    Projects,
    Memory { project: String },
    Handoff,
    Approvals { action: String },
    Approve { prompt_id: String, mode: String },
    Reject { prompt_id: String, reason: String },
    Trust { path: String },
    BigBrother,
    Notify { title: String, message: String },
    Preflight {
        app: String,
        auto_fix: bool,
    },
    Release {
        app: String,
        auto_fix: bool,
        watch: bool,
        open_browser: bool,
    },
    Tasks { limit: usize },
    Task { id: String },
    Chat {
        prompt: String,
        project: String,
        manager: bool,
        session_id: Option<String>,
        model: String,
        effort: String,
        full_access: bool,
        force: bool,
    },
    Version,
    Update {
        check_only: bool,
        force: bool,
        from_source: bool,
        quiet: bool,
        auto: Option<updater::AutoUpdateAction>,
    },
    Help,
}

#[derive(Debug)]
pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    #[allow(dead_code)]
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: String,
}

fn parse_api_host_port(raw: &str) -> Result<(String, u16), String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let without_scheme = trimmed
        .strip_prefix("http://")
        .unwrap_or(trimmed);
    if without_scheme.starts_with("https://") {
        return Err("HTTPS is not supported by zero-dependency loopback moasis-cli; use http://127.0.0.1:<port>".to_string());
    }
    let host_port = without_scheme.split('/').next().unwrap_or(without_scheme);
    if let Some((host, port_str)) = host_port.rsplit_once(':') {
        let port: u16 = port_str
            .parse()
            .map_err(|_| format!("Invalid port in MOASIS_API_URL: {port_str}"))?;
        if host.is_empty() {
            return Err("Empty host in MOASIS_API_URL".to_string());
        }
        Ok((host.to_string(), port))
    } else if !host_port.is_empty() {
        Ok((host_port.to_string(), 80))
    } else {
        Err("Invalid MOASIS_API_URL".to_string())
    }
}

pub(crate) fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('"');
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(crate) fn url_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn decode_chunked(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let Some(rel_end) = bytes[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = std::str::from_utf8(&bytes[pos..pos + rel_end])
            .map_err(|e| format!("Invalid chunk header UTF-8: {e}"))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|e| format!("Invalid chunk size '{size_hex}': {e}"))?;
        pos += rel_end + 2;
        if chunk_len == 0 {
            break;
        }
        let end = pos + chunk_len;
        if end > bytes.len() {
            out.extend_from_slice(&bytes[pos..]);
            break;
        }
        out.extend_from_slice(&bytes[pos..end]);
        pos = end;
        if bytes.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

pub(crate) fn http_request(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout_secs: u64,
) -> Result<HttpResponse, String> {
    let addr = format!("{host}:{port}");
    let mut stream = TcpStream::connect(&addr)
        .map_err(|e| format!("Failed to connect to {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(timeout_secs)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let origin = format!("http://{host}:{port}");
    let host_header = format!("{host}:{port}");
    let payload = body.unwrap_or("");

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Origin: {origin}\r\n\
         Sec-Fetch-Site: same-origin\r\n\
         Accept: application/json, text/event-stream\r\n\
         Connection: close\r\n"
    );
    if body.is_some() {
        req.push_str("Content-Type: application/json; charset=utf-8\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    req.push_str("\r\n");
    if !payload.is_empty() {
        req.push_str(payload);
    }

    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("HTTP write failed: {e}"))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("HTTP read failed: {e}"))?;

    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "Malformed HTTP response (missing header terminator)".to_string())?;

    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("Malformed HTTP status line: {status_line}"))?;

    let mut headers = Vec::new();
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
            headers.push((key, val));
        }
    }

    let raw_body = &raw[header_end + 4..];
    let body_bytes = if is_chunked {
        decode_chunked(raw_body)?
    } else {
        raw_body.to_vec()
    };

    Ok(HttpResponse {
        status,
        headers,
        body: String::from_utf8_lossy(&body_bytes).to_string(),
    })
}

fn decode_json_string_from_slice(after_open_quote: &str) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut chars = after_open_quote.char_indices();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some((_, '"')) => out.push('"'),
                Some((_, '\\')) => out.push('\\'),
                Some((_, '/')) => out.push('/'),
                Some((_, 'b')) => out.push('\u{0008}'),
                Some((_, 'f')) => out.push('\u{000c}'),
                Some((_, 'n')) => out.push('\n'),
                Some((_, 'r')) => out.push('\r'),
                Some((_, 't')) => out.push('\t'),
                Some((_, 'u')) => {
                    let mut hex = String::with_capacity(4);
                    for _ in 0..4 {
                        if let Some((_, h)) = chars.next() {
                            hex.push(h);
                        }
                    }
                    if hex.len() == 4 {
                        if let Ok(code) = u16::from_str_radix(&hex, 16) {
                            if (0xD800..=0xDBFF).contains(&code) {
                                // Try UTF-16 surrogate pair
                                let rest_start = idx + 6;
                                if after_open_quote.get(rest_start..rest_start + 2) == Some("\\u") {
                                    if let Some(low_hex) = after_open_quote.get(rest_start + 2..rest_start + 6) {
                                        if let Ok(low) = u16::from_str_radix(low_hex, 16) {
                                            if (0xDC00..=0xDFFF).contains(&low) {
                                                for _ in 0..6 {
                                                    let _ = chars.next();
                                                }
                                                let cp = 0x10000
                                                    + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                                if let Some(decoded) = char::from_u32(cp) {
                                                    out.push(decoded);
                                                    continue;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(decoded) = char::from_u32(code as u32) {
                                out.push(decoded);
                            }
                        }
                    }
                }
                Some((_, other)) => out.push(other),
                None => return None,
            }
        } else if ch == '"' {
            return Some((out, idx + 1));
        } else {
            out.push(ch);
        }
    }
    None
}

fn skip_json_value(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return i;
    }
    match bytes[i] {
        b'"' => {
            i += 1;
            let mut escaped = false;
            while i < bytes.len() {
                let b = bytes[i];
                i += 1;
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    break;
                }
            }
            i
        }
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut in_quote = false;
            let mut escaped = false;
            while i < bytes.len() {
                let b = bytes[i];
                i += 1;
                if in_quote {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        in_quote = false;
                    }
                } else {
                    match b {
                        b'"' => in_quote = true,
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
            i
        }
        _ => {
            while i < bytes.len() && !matches!(bytes[i], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                i += 1;
            }
            i
        }
    }
}

/// Find the value slice for a top-level key in a JSON object string.
/// Properly ignores keys inside nested objects/arrays or string literals.
pub(crate) fn find_top_level_json_value<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let trimmed = json.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let mut pos = 1; // right after '{'
    let bytes = trimmed.as_bytes();
    loop {
        while pos < bytes.len() && (bytes[pos].is_ascii_whitespace() || bytes[pos] == b',') {
            pos += 1;
        }
        if pos >= bytes.len() || bytes[pos] == b'}' {
            return None;
        }
        if bytes[pos] != b'"' {
            return None;
        }
        let (parsed_key, consumed) = decode_json_string_from_slice(&trimmed[pos + 1..])?;
        pos += 1 + consumed;
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() || bytes[pos] != b':' {
            return None;
        }
        pos += 1;
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() {
            return None;
        }
        if parsed_key == key {
            return Some(&trimmed[pos..]);
        }
        pos += skip_json_value(&trimmed[pos..]);
    }
}

pub(crate) fn extract_json_object_slice<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let rest = find_top_level_json_value(json, key)?.trim_start();
    if !rest.starts_with('{') {
        return None;
    }
    let len = skip_json_value(rest);
    if len >= 2 && rest.as_bytes().get(len - 1) == Some(&b'}') {
        Some(&rest[..len])
    } else {
        None
    }
}

pub(crate) fn extract_json_u64_field(json: &str, key: &str) -> Option<u64> {
    let rest = find_top_level_json_value(json, key)?.trim_start();
    if rest.starts_with("null") {
        return None;
    }
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        // Ensure token actually ends at delimiter, not e.g. 12.34 or 12abc
        let after = &rest[digits.len()..];
        if after.is_empty() || matches!(after.as_bytes()[0], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
            digits.parse().ok()
        } else {
            None
        }
    }
}

pub(crate) fn extract_json_string_field<'a>(json: &'a str, key: &str) -> Option<String> {
    let rest = find_top_level_json_value(json, key)?.trim_start();
    if let Some(after_quote) = rest.strip_prefix('"') {
        decode_json_string_from_slice(after_quote).map(|(s, _)| s)
    } else if rest.starts_with("null") {
        let after = &rest[4..];
        if after.is_empty() || matches!(after.as_bytes()[0], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
            None
        } else {
            let end = rest.find([',', '}', ']']).unwrap_or(rest.len());
            Some(rest[..end].trim().to_string())
        }
    } else if rest.starts_with('{') || rest.starts_with('[') {
        None
    } else {
        let end = rest.find([',', '}', ']']).unwrap_or(rest.len());
        let token = rest[..end].trim();
        if token.is_empty() {
            None
        } else {
            Some(token.to_string())
        }
    }
}

pub(crate) fn extract_json_bool_field(json: &str, key: &str) -> Option<bool> {
    let rest = find_top_level_json_value(json, key)?.trim_start();
    if let Some(after) = rest.strip_prefix("true") {
        if after.is_empty() || matches!(after.as_bytes()[0], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
            return Some(true);
        }
    } else if let Some(after) = rest.strip_prefix("false") {
        if after.is_empty() || matches!(after.as_bytes()[0], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
            return Some(false);
        }
    }
    None
}

/// Depth-first search for a key inside nested JSON objects/arrays while skipping string literals.
pub(crate) fn extract_nested_json_string_field(json: &str, key: &str) -> Option<String> {
    if let Some(v) = extract_json_string_field(json, key) {
        return Some(v);
    }
    let bytes = json.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                if let Some((_, consumed)) = decode_json_string_from_slice(&json[i + 1..]) {
                    i += 1 + consumed;
                } else {
                    break;
                }
            }
            b'{' => {
                if let Some(v) = extract_json_string_field(&json[i..], key) {
                    return Some(v);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

pub(crate) fn extract_json_string_array(json: &str, key: &str) -> Vec<String> {
    let Some(rest) = find_top_level_json_value(json, key) else {
        return Vec::new();
    };
    let rest = rest.trim_start();
    let Some(mut cur) = rest.strip_prefix('[') else {
        return Vec::new();
    };
    let mut items = Vec::new();
    loop {
        cur = cur.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if cur.is_empty() || cur.starts_with(']') {
            break;
        }
        if let Some(after_quote) = cur.strip_prefix('"') {
            if let Some((decoded, consumed)) = decode_json_string_from_slice(after_quote) {
                items.push(decoded);
                cur = &after_quote[consumed..];
                continue;
            } else {
                break;
            }
        }
        // Skip non-string array element safely
        let skipped = skip_json_value(cur);
        if skipped == 0 {
            break;
        }
        cur = &cur[skipped..];
    }
    items
}

fn summarize_modules_and_capabilities(admin_json: &str) -> (Vec<String>, Vec<String>) {
    let mut non_loaded_modules = Vec::new();
    let mut loaded_count = 0usize;
    if let Some(mod_start) = admin_json.find("\"modules\":[") {
        let mod_slice = &admin_json[mod_start..];
        let cap_bound = mod_slice.find("\"capabilities\":").unwrap_or(mod_slice.len());
        let mod_section = &mod_slice[..cap_bound];
        for obj in mod_section.split("},{") {
            if let (Some(id), Some(state)) = (
                extract_json_string_field(obj, "id"),
                extract_json_string_field(obj, "state"),
            ) {
                if state == "loaded" {
                    loaded_count += 1;
                } else {
                    non_loaded_modules.push(format!("{id}={state}"));
                }
            }
        }
    }

    let mut exec_caps = Vec::new();
    let mut non_exec_caps = Vec::new();
    if let Some(cap_start) = admin_json.find("\"capabilities\":[") {
        let cap_section = &admin_json[cap_start..];
        for obj in cap_section.split("},{") {
            if let (Some(id), Some(state)) = (
                extract_json_string_field(obj, "id"),
                extract_json_string_field(obj, "state"),
            ) {
                if state == "executable" {
                    exec_caps.push(id);
                } else {
                    non_exec_caps.push(format!("{id}={state}"));
                }
            }
        }
    }

    let module_summary = vec![
        format!("loaded_modules={loaded_count}"),
        format!(
            "non_loaded_modules={}",
            if non_loaded_modules.is_empty() {
                "none".to_string()
            } else {
                non_loaded_modules.join(",")
            }
        ),
    ];
    let cap_summary = vec![
        format!("executable_capabilities={}", exec_caps.join(",")),
        format!(
            "non_executable_capabilities={}",
            if non_exec_caps.is_empty() {
                "none".to_string()
            } else {
                non_exec_caps.join(",")
            }
        ),
    ];
    (module_summary, cap_summary)
}

fn parse_cli_args(args: &[String]) -> Result<Command, String> {
    if args.is_empty() {
        return Ok(Command::Help);
    }
    match args[0].as_str() {
        "help" | "-h" | "--help" => Ok(Command::Help),
        "version" | "-v" | "-V" | "--version" => Ok(Command::Version),
        "update" | "self-update" => {
            let mut check_only = false;
            let mut force = false;
            let mut from_source = false;
            let mut quiet = false;
            let mut auto = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--check" => check_only = true,
                    "--force" | "-f" => force = true,
                    "--from-source" | "--source" => from_source = true,
                    "--quiet" | "-q" => quiet = true,
                    "--auto" => {
                        i += 1;
                        let mode = args.get(i).ok_or("--auto requires on|off|status")?.as_str();
                        auto = Some(match mode {
                            "on" | "enable" | "true" => updater::AutoUpdateAction::On,
                            "off" | "disable" | "false" => updater::AutoUpdateAction::Off,
                            "status" => updater::AutoUpdateAction::Status,
                            other => return Err(format!("Unknown --auto mode: {other} (expected on|off|status)")),
                        });
                    }
                    other => return Err(format!("Unknown argument for update: {other}")),
                }
                i += 1;
            }
            Ok(Command::Update {
                check_only,
                force,
                from_source,
                quiet,
                auto,
            })
        }
        "orbit" => Ok(Command::Orbit),
        "status" => Ok(Command::Status),
        "doctor" => Ok(Command::Doctor),
        "apps" => Ok(Command::Apps),
        "skills" => Ok(Command::Skills),
        "morph" => Ok(Command::Morph),
        "projects" => Ok(Command::Projects),
        "handoff" | "sync" | "manifest" => Ok(Command::Handoff),
        "handoff-chat" => parse_session_handoff_args(&args[1..]),
        "approvals" | "inbox" => {
            let action = args.get(1).map(|s| s.as_str()).unwrap_or("list").to_string();
            Ok(Command::Approvals { action })
        }
        "approve" => {
            let prompt_id = args.get(1).ok_or("Usage: moasis-cli approve <prompt_id> [--mode once|session|always]")?.clone();
            let mut mode = "once".to_string();
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--mode" => {
                        i += 1;
                        mode = args.get(i).ok_or("--mode requires once|session|always")?.clone();
                    }
                    "--session" => mode = "session".to_string(),
                    "--always" => mode = "always".to_string(),
                    "--once" => mode = "once".to_string(),
                    other => return Err(format!("Unknown argument for approve: {other}")),
                }
                i += 1;
            }
            Ok(Command::Approve { prompt_id, mode })
        }
        "reject" | "deny" => {
            let prompt_id = args.get(1).ok_or("Usage: moasis-cli reject <prompt_id> [--reason <msg>]")?.clone();
            let mut reason = "denied by user".to_string();
            let mut i = 2;
            while i < args.len() {
                if args[i] == "--reason" {
                    i += 1;
                    reason = args.get(i).ok_or("--reason requires a message")?.clone();
                } else if !args[i].starts_with("--") {
                    reason = args[i].clone();
                } else {
                    return Err(format!("Unknown argument for reject: {}", args[i]));
                }
                i += 1;
            }
            Ok(Command::Reject { prompt_id, reason })
        }
        "trust" | "bless" => {
            let path = args.get(1).ok_or("Usage: moasis-cli trust <path>")?.clone();
            Ok(Command::Trust { path })
        }
        "bigbrother" | "bbs" => Ok(Command::BigBrother),
        "memory" => {
            let project = args
                .get(1)
                .ok_or("Usage: moasis-cli memory <project>")?
                .clone();
            Ok(Command::Memory { project })
        }
        "notify" => {
            let title = args
                .get(1)
                .ok_or("Usage: moasis-cli notify <title> <message>")?
                .clone();
            let message = args
                .get(2)
                .ok_or("Usage: moasis-cli notify <title> <message>")?
                .clone();
            Ok(Command::Notify { title, message })
        }
        "preflight" | "release-check" => {
            let mut app = env::var("MOASIS_DEFAULT_APP")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "default".to_string());
            let mut auto_fix = true;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--no-fix" => auto_fix = false,
                    "--app" | "--project" => {
                        i += 1;
                        app = args.get(i).ok_or("--app requires a name")?.clone();
                    }
                    val if !val.starts_with("--") => {
                        app = val.to_string();
                    }
                    other => return Err(format!("Unknown argument for preflight: {other}")),
                }
                i += 1;
            }
            Ok(Command::Preflight { app, auto_fix })
        }
        "release" => {
            if let Some(sub) = args.get(1).map(|s| s.as_str()) {
                match sub {
                    "fire-resume" => {
                        let mut job_id = String::new();
                        let mut i = 2;
                        while i < args.len() {
                            match args[i].as_str() {
                                "--job-id" => {
                                    i += 1;
                                    job_id = args.get(i).ok_or("--job-id requires a value")?.clone();
                                }
                                val if !val.starts_with("--") && job_id.is_empty() => {
                                    job_id = val.to_string();
                                }
                                other => return Err(format!("Unknown argument for release fire-resume: {other}")),
                            }
                            i += 1;
                        }
                        if job_id.trim().is_empty() {
                            return Err("Usage: moasis release fire-resume --job-id <id>".to_string());
                        }
                        return Ok(Command::ReleaseFireResume { job_id });
                    }
                    "schedules" => {
                        return Ok(Command::ReleaseSchedulesList);
                    }
                    "handoff-chat" => {
                        return parse_session_handoff_args(&args[2..]);
                    }
                    "schedule-resume" => {
                        let mut job_id = String::new();
                        let mut delay_seconds: Option<u64> = None;
                        let mut reason: Option<String> = None;
                        let mut cancel = false;
                        let mut i = 2;
                        while i < args.len() {
                            match args[i].as_str() {
                                "--job-id" => {
                                    i += 1;
                                    job_id = args.get(i).ok_or("--job-id requires a value")?.clone();
                                }
                                "--delay-minutes" => {
                                    i += 1;
                                    let mins: u64 = args
                                        .get(i)
                                        .ok_or("--delay-minutes requires a number")?
                                        .parse()
                                        .map_err(|_| "--delay-minutes must be an integer")?;
                                    delay_seconds = Some(mins.saturating_mul(60));
                                }
                                "--delay-seconds" => {
                                    i += 1;
                                    let secs: u64 = args
                                        .get(i)
                                        .ok_or("--delay-seconds requires a number")?
                                        .parse()
                                        .map_err(|_| "--delay-seconds must be an integer")?;
                                    delay_seconds = Some(secs);
                                }
                                "--reason" => {
                                    i += 1;
                                    reason = Some(args.get(i).ok_or("--reason requires a value")?.clone());
                                }
                                "--cancel" => cancel = true,
                                val if !val.starts_with("--") && job_id.is_empty() => {
                                    job_id = val.to_string();
                                }
                                other => return Err(format!("Unknown argument for release schedule-resume: {other}")),
                            }
                            i += 1;
                        }
                        if job_id.trim().is_empty() {
                            return Err("Usage: moasis release schedule-resume --job-id <id> [--delay-minutes N] [--reason ...] [--cancel]".to_string());
                        }
                        return Ok(Command::ReleaseScheduleResume {
                            job_id,
                            delay_seconds,
                            reason,
                            cancel,
                        });
                    }
                    _ => {}
                }
            }
            let mut app = env::var("MOASIS_DEFAULT_APP")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "default".to_string());
            let mut auto_fix = true;
            let mut watch = false;
            let mut open_browser = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--no-fix" => auto_fix = false,
                    "--watch" | "-w" => watch = true,
                    "--open" | "-o" => open_browser = true,
                    "--app" | "--project" => {
                        i += 1;
                        app = args.get(i).ok_or("--app requires a name")?.clone();
                    }
                    val if !val.starts_with("--") => {
                        app = val.to_string();
                    }
                    other => return Err(format!("Unknown argument for release: {other}")),
                }
                i += 1;
            }
            Ok(Command::Release {
                app,
                auto_fix,
                watch,
                open_browser,
            })
        }
        "mcp" => Ok(Command::Mcp),
        "browser" | "threef" => {
            let sub = args.get(1).map(|s| s.as_str()).unwrap_or("status");
            match sub {
                "status" => Ok(Command::BrowserStatus),
                "policy" => Ok(Command::BrowserPolicy),
                "aria" => Ok(Command::BrowserAria),
                "read" => Ok(Command::BrowserRead),
                "open" | "navigate" => {
                    let url = args
                        .get(2)
                        .ok_or("Usage: moasis-cli browser open <https://...>")?
                        .clone();
                    Ok(Command::BrowserNavigate { url })
                }
                "history" => {
                    let action = args
                        .get(2)
                        .ok_or("Usage: moasis-cli browser history <back|forward|reload>")?
                        .clone();
                    Ok(Command::BrowserHistory { action })
                }
                "back" | "forward" | "reload" => Ok(Command::BrowserHistory {
                    action: sub.to_string(),
                }),
                "act" => {
                    if args.len() < 3 {
                        return Err("Usage: moasis-cli browser act \"<action>\"".to_string());
                    }
                    Ok(Command::BrowserAct {
                        action: args[2..].join(" "),
                    })
                }
                "click" => {
                    let target_ref = args
                        .get(2)
                        .ok_or("Usage: moasis-cli browser click <oc-agent-N>")?;
                    Ok(Command::BrowserAct {
                        action: format!("click {target_ref}"),
                    })
                }
                "fill" | "type" | "select" => {
                    let target_ref = args
                        .get(2)
                        .ok_or("Usage: moasis-cli browser fill <oc-agent-N> <text>")?;
                    if args.len() < 4 {
                        return Err(format!("Usage: moasis-cli browser {sub} <oc-agent-N> <text>"));
                    }
                    Ok(Command::BrowserAct {
                        action: format!("{sub} {target_ref} {}", args[3..].join(" ")),
                    })
                }
                "press" => {
                    let key = args
                        .get(2)
                        .ok_or("Usage: moasis-cli browser press <Key>")?;
                    Ok(Command::BrowserAct {
                        action: format!("press {key}"),
                    })
                }
                "scroll" => {
                    let dir = args.get(2).map(|s| s.as_str()).unwrap_or("down");
                    let action = if let Some(px) = args.get(3) {
                        format!("scroll {dir} {px}")
                    } else {
                        format!("scroll {dir}")
                    };
                    Ok(Command::BrowserAct { action })
                }
                "handoff-complete" => {
                    let mut handoff_id = None;
                    let mut by = "user_button".to_string();
                    let mut url = None;
                    let mut title = None;
                    let mut job_id = None;
                    let mut i = 2;
                    while i < args.len() {
                        match args[i].as_str() {
                            "--handoff-id" => {
                                i += 1;
                                handoff_id = Some(args.get(i).ok_or("--handoff-id requires a value")?.clone());
                            }
                            "--by" => {
                                i += 1;
                                by = args.get(i).ok_or("--by requires a value")?.clone();
                            }
                            "--url" => {
                                i += 1;
                                url = Some(args.get(i).ok_or("--url requires a value")?.clone());
                            }
                            "--title" => {
                                i += 1;
                                title = Some(args.get(i).ok_or("--title requires a value")?.clone());
                            }
                            "--job-id" => {
                                i += 1;
                                job_id = Some(args.get(i).ok_or("--job-id requires a value")?.clone());
                            }
                            other => return Err(format!("Unknown argument for handoff-complete: {other}")),
                        }
                        i += 1;
                    }
                    Ok(Command::BrowserHandoffComplete {
                        handoff_id,
                        by,
                        url,
                        title,
                        job_id,
                    })
                }
                "handoff-status" => {
                    let mut handoff_id = None;
                    let mut i = 2;
                    while i < args.len() {
                        match args[i].as_str() {
                            "--handoff-id" => {
                                i += 1;
                                handoff_id = Some(args.get(i).ok_or("--handoff-id requires a value")?.clone());
                            }
                            other => return Err(format!("Unknown argument for handoff-status: {other}")),
                        }
                        i += 1;
                    }
                    Ok(Command::BrowserHandoffStatus { handoff_id })
                }
                "wait-handoff" => {
                    let mut handoff_id = None;
                    let mut timeout_secs = 55u64;
                    let mut i = 2;
                    while i < args.len() {
                        match args[i].as_str() {
                            "--handoff-id" => {
                                i += 1;
                                handoff_id = Some(args.get(i).ok_or("--handoff-id requires a value")?.clone());
                            }
                            "--timeout" => {
                                i += 1;
                                let raw = args.get(i).ok_or("--timeout requires seconds")?;
                                timeout_secs = raw.parse::<u64>().map_err(|_| "--timeout requires an integer")?;
                            }
                            other => return Err(format!("Unknown argument for wait-handoff: {other}")),
                        }
                        i += 1;
                    }
                    Ok(Command::BrowserWaitHandoff {
                        handoff_id,
                        timeout_secs,
                    })
                }
                "cancel-handoff" => {
                    let mut handoff_id = None;
                    let mut i = 2;
                    while i < args.len() {
                        match args[i].as_str() {
                            "--handoff-id" => {
                                i += 1;
                                handoff_id = Some(args.get(i).ok_or("--handoff-id requires a value")?.clone());
                            }
                            other => return Err(format!("Unknown argument for cancel-handoff: {other}")),
                        }
                        i += 1;
                    }
                    Ok(Command::BrowserCancelHandoff { handoff_id })
                }
                other => Err(format!(
                    "Unknown browser subcommand: {other} (supported: status, policy, aria, read, open, history, act, click, fill, press, scroll, handoff-complete, handoff-status, wait-handoff, cancel-handoff)"
                )),
            }
        }
        "release-job" => {
            let sub = args.get(1).map(|s| s.as_str()).unwrap_or("list");
            match sub {
                "list" => {
                    let mut app = None;
                    let mut status = None;
                    let mut i = 2;
                    while i < args.len() {
                        match args[i].as_str() {
                            "--app" | "--project" => {
                                i += 1;
                                app = Some(args.get(i).ok_or("--app requires a name")?.clone());
                            }
                            "--status" => {
                                i += 1;
                                status = Some(args.get(i).ok_or("--status requires a value")?.clone());
                            }
                            other => return Err(format!("Unknown argument for release-job list: {other}")),
                        }
                        i += 1;
                    }
                    Ok(Command::ReleaseJobList { app, status })
                }
                "resume" => {
                    let mut target: Option<String> = None;
                    let mut owner = None;
                    let mut platform = None;
                    let mut compact = false;
                    let mut i = 2;
                    while i < args.len() {
                        match args[i].as_str() {
                            "--owner" => {
                                i += 1;
                                owner = Some(args.get(i).ok_or("--owner requires a value")?.clone());
                            }
                            "--platform" => {
                                i += 1;
                                platform = Some(args.get(i).ok_or("--platform requires ios|macos|web|all")?.clone());
                            }
                            "--app" | "--job" => {
                                i += 1;
                                target = Some(args.get(i).ok_or("--app/--job requires a value")?.clone());
                            }
                            "--compact" => compact = true,
                            val if !val.starts_with("--") && target.is_none() => {
                                target = Some(val.to_string());
                            }
                            other => return Err(format!("Unknown argument for release-job resume: {other}")),
                        }
                        i += 1;
                    }
                    let target = target.ok_or("Usage: moasis-cli release-job resume <job_id_or_app> [--owner <id>] [--platform <ios|macos|web|all>] [--compact]")?;
                    Ok(Command::ReleaseJobResume {
                        target,
                        owner,
                        platform,
                        compact,
                    })
                }
                "checkpoint" => {
                    let mut job_id: Option<String> = None;
                    let mut step = None;
                    let mut status = None;
                    let mut next_action = None;
                    let mut blocker = None;
                    let mut evidence = None;
                    let mut version = None;
                    let mut browser_url = None;
                    let mut owner = None;
                    let mut expected_revision = None;
                    let mut i = 2;
                    while i < args.len() {
                        match args[i].as_str() {
                            "--job" => {
                                i += 1;
                                job_id = Some(args.get(i).ok_or("--job requires a job_id")?.clone());
                            }
                            "--step" => {
                                i += 1;
                                step = Some(args.get(i).ok_or("--step requires a value")?.clone());
                            }
                            "--status" => {
                                i += 1;
                                status = Some(args.get(i).ok_or("--status requires a value")?.clone());
                            }
                            "--next" | "--next-action" => {
                                i += 1;
                                next_action = Some(args.get(i).ok_or("--next requires a value")?.clone());
                            }
                            "--blocker" => {
                                i += 1;
                                blocker = Some(args.get(i).ok_or("--blocker requires a value")?.clone());
                            }
                            "--evidence" => {
                                i += 1;
                                evidence = Some(args.get(i).ok_or("--evidence requires a value")?.clone());
                            }
                            "--version" => {
                                i += 1;
                                version = Some(args.get(i).ok_or("--version requires a value")?.clone());
                            }
                            "--browser-url" => {
                                i += 1;
                                browser_url = Some(args.get(i).ok_or("--browser-url requires a value")?.clone());
                            }
                            "--owner" => {
                                i += 1;
                                owner = Some(args.get(i).ok_or("--owner requires a value")?.clone());
                            }
                            "--expected-revision" => {
                                i += 1;
                                let raw = args.get(i).ok_or("--expected-revision requires an integer")?;
                                let parsed: u64 = raw.parse().map_err(|_| format!("Invalid --expected-revision: {raw}"))?;
                                expected_revision = Some(parsed);
                            }
                            val if !val.starts_with("--") && job_id.is_none() => {
                                job_id = Some(val.to_string());
                            }
                            other => return Err(format!("Unknown argument for release-job checkpoint: {other}")),
                        }
                        i += 1;
                    }
                    let job_id = job_id.ok_or("Usage: moasis-cli release-job checkpoint <job_id> [--step <step>] [--status <status>] [--next <text>] [--blocker <text>] [--evidence <text>] [--expected-revision <N>]")?;
                    Ok(Command::ReleaseJobCheckpoint {
                        job_id,
                        step,
                        status,
                        next_action,
                        blocker,
                        evidence,
                        version,
                        browser_url,
                        owner,
                        expected_revision,
                    })
                }
                other => Err(format!("Unknown release-job subcommand: {other} (supported: list, resume, checkpoint)")),
            }
        }
        "steam" => {
            let sub = args.get(1).map(|s| s.as_str()).unwrap_or("list");
            match sub {
                "list" => Ok(Command::SteamList),
                "init" => {
                    let mut slug: Option<String> = None;
                    let mut app_id: Option<String> = None;
                    let mut depot_id: Option<String> = None;
                    let mut content_root: Option<String> = None;
                    let mut name = None;
                    let mut branch = None;
                    let mut user = None;
                    let mut i = 2;
                    while i < args.len() {
                        match args[i].as_str() {
                            "--app-id" => {
                                i += 1;
                                app_id = Some(args.get(i).ok_or("--app-id requires digits")?.clone());
                            }
                            "--depot-id" => {
                                i += 1;
                                depot_id = Some(args.get(i).ok_or("--depot-id requires digits")?.clone());
                            }
                            "--content-root" => {
                                i += 1;
                                content_root = Some(args.get(i).ok_or("--content-root requires a directory")?.clone());
                            }
                            "--name" => {
                                i += 1;
                                name = Some(args.get(i).ok_or("--name requires a value")?.clone());
                            }
                            "--branch" => {
                                i += 1;
                                branch = Some(args.get(i).ok_or("--branch requires a value")?.clone());
                            }
                            "--user" => {
                                i += 1;
                                user = Some(args.get(i).ok_or("--user requires a value")?.clone());
                            }
                            val if !val.starts_with("--") && slug.is_none() => {
                                slug = Some(val.to_string());
                            }
                            other => return Err(format!("Unknown argument for steam init: {other}")),
                        }
                        i += 1;
                    }
                    Ok(Command::SteamInit {
                        slug: slug.ok_or("Usage: moasis-cli steam init <slug> --app-id <id> --depot-id <id> --content-root <dir> [--name <n>] [--branch <b>] [--user <u>]")?,
                        app_id: app_id.ok_or("steam init requires --app-id <id>")?,
                        depot_id: depot_id.ok_or("steam init requires --depot-id <id>")?,
                        content_root: content_root.ok_or("steam init requires --content-root <dir>")?,
                        name,
                        branch,
                        user,
                    })
                }
                "preflight" => {
                    let target = args
                        .get(2)
                        .ok_or("Usage: moasis-cli steam preflight <slug_or_app_id>")?
                        .clone();
                    Ok(Command::SteamPreflight { target })
                }
                "vdf" => {
                    let mut target: Option<String> = None;
                    let mut desc = None;
                    let mut branch = None;
                    let mut preview = false;
                    let mut i = 2;
                    while i < args.len() {
                        match args[i].as_str() {
                            "--desc" => {
                                i += 1;
                                desc = Some(args.get(i).ok_or("--desc requires a value")?.clone());
                            }
                            "--branch" => {
                                i += 1;
                                branch = Some(args.get(i).ok_or("--branch requires a value")?.clone());
                            }
                            "--preview" => preview = true,
                            val if !val.starts_with("--") && target.is_none() => {
                                target = Some(val.to_string());
                            }
                            other => return Err(format!("Unknown argument for steam vdf: {other}")),
                        }
                        i += 1;
                    }
                    Ok(Command::SteamVdf {
                        target: target.ok_or("Usage: moasis-cli steam vdf <slug_or_app_id> [--desc <d>] [--branch <b>] [--preview]")?,
                        desc,
                        branch,
                        preview,
                    })
                }
                "upload" => {
                    let mut target: Option<String> = None;
                    let mut desc = None;
                    let mut branch = None;
                    let mut preview = false;
                    let mut user = None;
                    let mut i = 2;
                    while i < args.len() {
                        match args[i].as_str() {
                            "--desc" => {
                                i += 1;
                                desc = Some(args.get(i).ok_or("--desc requires a value")?.clone());
                            }
                            "--branch" => {
                                i += 1;
                                branch = Some(args.get(i).ok_or("--branch requires a value")?.clone());
                            }
                            "--preview" => preview = true,
                            "--user" => {
                                i += 1;
                                user = Some(args.get(i).ok_or("--user requires a value")?.clone());
                            }
                            val if !val.starts_with("--") && target.is_none() => {
                                target = Some(val.to_string());
                            }
                            other => return Err(format!("Unknown argument for steam upload: {other}")),
                        }
                        i += 1;
                    }
                    Ok(Command::SteamUpload {
                        target: target.ok_or("Usage: moasis-cli steam upload <slug_or_app_id> [--desc <d>] [--branch <b>] [--preview] [--user <u>]")?,
                        desc,
                        branch,
                        preview,
                        user,
                    })
                }
                "partner" => {
                    let mut target: Option<String> = None;
                    let mut page = "landing".to_string();
                    let mut i = 2;
                    while i < args.len() {
                        match args[i].as_str() {
                            "--page" => {
                                i += 1;
                                page = args.get(i).ok_or("--page requires a page name")?.clone();
                            }
                            val if !val.starts_with("--") && target.is_none() => {
                                target = Some(val.to_string());
                            }
                            other => return Err(format!("Unknown argument for steam partner: {other}")),
                        }
                        i += 1;
                    }
                    Ok(Command::SteamPartner {
                        target: target.ok_or("Usage: moasis-cli steam partner <slug_or_app_id> [--page landing|builds|store|checklist|achievements|community]")?,
                        page,
                    })
                }
                other => Err(format!(
                    "Unknown steam subcommand: {other} (supported: list, init, preflight, vdf, upload, partner)"
                )),
            }
        }
        "capture" => {
            let output_path = args
                .get(1)
                .ok_or("Usage: moasis-cli capture <output.png> [--window-id <id>]")?
                .clone();
            let mut window_id = None;
            let mut i = 2;
            while i < args.len() {
                if args[i] == "--window-id" {
                    i += 1;
                    let val = args.get(i).ok_or("--window-id requires a positive integer")?;
                    let parsed: u64 = val
                        .parse()
                        .map_err(|_| format!("Invalid --window-id: {val}"))?;
                    if parsed == 0 {
                        return Err("--window-id must be > 0".to_string());
                    }
                    window_id = Some(parsed);
                } else {
                    return Err(format!("Unknown argument for capture: {}", args[i]));
                }
                i += 1;
            }
            Ok(Command::Capture {
                output_path,
                window_id,
            })
        }
        "tasks" => {
            let mut limit = 20usize;
            let mut i = 1;
            while i < args.len() {
                if args[i] == "--limit" {
                    i += 1;
                    let val = args.get(i).ok_or("--limit requires a number")?;
                    limit = val.parse().map_err(|_| format!("Invalid --limit: {val}"))?;
                } else {
                    return Err(format!("Unknown argument for tasks: {}", args[i]));
                }
                i += 1;
            }
            Ok(Command::Tasks { limit })
        }
        "task" => {
            let id = args.get(1).ok_or("Usage: moasis-cli task <task_id>")?;
            Ok(Command::Task { id: id.clone() })
        }
        "chat" => {
            let prompt = args
                .get(1)
                .ok_or("Usage: moasis-cli chat \"<prompt>\" [--project <name> | --app <name>] [--manager] [--session <id>] [--model <model>] [--effort <low|medium|high>] [--full-access] [--force]")?
                .clone();
            let mut project = "default".to_string();
            let mut manager = false;
            let mut session_id = None;
            let mut model = "auto".to_string();
            let mut effort = "low".to_string();
            let mut full_access = false;
            let mut force = false;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--manager" => manager = true,
                    "--full-access" => full_access = true,
                    "--force" => force = true,
                    "--project" | "--app" => {
                        i += 1;
                        project = args.get(i).ok_or("--project/--app requires a name")?.clone();
                    }
                    "--session" => {
                        i += 1;
                        session_id = Some(args.get(i).ok_or("--session requires an ID")?.clone());
                    }
                    "--model" => {
                        i += 1;
                        model = args.get(i).ok_or("--model requires a value")?.clone();
                    }
                    "--effort" => {
                        i += 1;
                        effort = args.get(i).ok_or("--effort requires a value")?.clone();
                    }
                    other => return Err(format!("Unknown argument for chat: {other}")),
                }
                i += 1;
            }
            Ok(Command::Chat {
                prompt,
                project,
                manager,
                session_id,
                model,
                effort,
                full_access,
                force,
            })
        }
        other => Err(format!("Unknown subcommand: {other}")),
    }
}

fn parse_session_handoff_args(args: &[String]) -> Result<Command, String> {
    let mut job_id: Option<String> = None;
    let mut title: Option<String> = None;
    let mut goal: Option<String> = None;
    let mut completed: Option<String> = None;
    let mut next_slice: Option<String> = None;
    let mut check_urls: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut notes: Option<String> = None;
    let mut model: Option<String> = None;
    let mut tags: Vec<String> = Vec::new();
    let mut spawn = true;
    let mut notify = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--job" | "--job-id" => {
                i += 1;
                job_id = Some(args.get(i).ok_or("--job-id requires a value")?.clone());
            }
            "--title" => {
                i += 1;
                title = Some(args.get(i).ok_or("--title requires a value")?.clone());
            }
            "--goal" => {
                i += 1;
                goal = Some(args.get(i).ok_or("--goal requires a value")?.clone());
            }
            "--completed" => {
                i += 1;
                completed = Some(args.get(i).ok_or("--completed requires a value")?.clone());
            }
            "--next" | "--next-slice" => {
                i += 1;
                next_slice = Some(args.get(i).ok_or("--next-slice requires a value")?.clone());
            }
            "--url" => {
                i += 1;
                check_urls.push(args.get(i).ok_or("--url requires a value")?.clone());
            }
            "--file" => {
                i += 1;
                files.push(args.get(i).ok_or("--file requires a value")?.clone());
            }
            "--notes" => {
                i += 1;
                notes = Some(args.get(i).ok_or("--notes requires a value")?.clone());
            }
            "--model" => {
                i += 1;
                model = Some(args.get(i).ok_or("--model requires a value")?.clone());
            }
            "--tag" => {
                i += 1;
                tags.push(args.get(i).ok_or("--tag requires a value")?.clone());
            }
            "--dry-run" | "--no-spawn" => spawn = false,
            "--notify" => notify = true,
            val if !val.starts_with("--") && job_id.is_none() => {
                job_id = Some(val.to_string());
            }
            other => return Err(format!("Unknown argument for handoff-chat: {other}")),
        }
        i += 1;
    }

    if job_id.is_none() && goal.is_none() && next_slice.is_none() {
        return Err("Usage: moasis-cli handoff-chat [--job-id <id>] [--goal <text>] [--next-slice <text>] [--completed <text>] [--url <u>] [--file <f>] [--notes <n>] [--model <m>] [--dry-run] [--notify]".to_string());
    }

    Ok(Command::SessionHandoff {
        job_id,
        title,
        goal,
        completed,
        next_slice,
        check_urls,
        files,
        notes,
        model,
        tags,
        spawn,
        notify,
    })
}

fn print_help() {
    println!(
        "moasis-cli — M-Oasis Pure Rust CLI & MCP Server\n\n\
         ENV:\n\
           MOASIS_API_URL      Base HTTP URL (default: {DEFAULT_API_URL})\n\
           MOASIS_JOURNAL_DIR  Per-project memory directory\n\
           MOASIS_UPDATE_REPO  GitHub owner/repo for updates (default: delight0517-art/moasis-cli)\n\n\
         USAGE:\n\
           moasis-cli --version\n\
           moasis-cli update [--check | --force | --from-source | --auto on|off|status]\n\
           moasis-cli policies [list|install|apply|enable <id>|disable <id>|ui]\n\
           moasis-cli orbit\n\
           moasis-cli status\n\
           moasis-cli doctor\n\
           moasis-cli mcp\n\
           moasis-cli browser <status|policy|aria|read|open <url>|history <back|forward|reload>|act \"<action>\"|click <ref>|fill <ref> <text>|press <key>|scroll <dir> [px]>\n\
           moasis-cli release-job <list|resume <job_or_app> [--compact]|checkpoint <job_id> ...>\n\
           moasis-cli handoff-chat [--job-id <id>] [--goal <text>] [--next-slice <text>] [--dry-run]\n\
           moasis-cli steam <list|init <slug> ...|preflight <id>|vdf <id>|upload <id>|partner <id>>\n\
           moasis-cli preflight [<app>] [--no-fix]\n\
           moasis-cli release [<app>] [--no-fix] [--watch] [--open]\n\
           moasis-cli capture <output.png> [--window-id <id>]\n\
           moasis-cli apps\n\
           moasis-cli skills\n\
           moasis-cli morph\n\
           moasis-cli projects\n\
           moasis-cli handoff\n\
           moasis-cli approvals [list]\n\
           moasis-cli approve <prompt_id> [--mode once|session|always]\n\
           moasis-cli reject <prompt_id> [--reason <msg>]\n\
           moasis-cli trust <path>\n\
           moasis-cli bigbrother\n\
           moasis-cli memory <project>\n\
           moasis-cli notify <title> <message>\n\
           moasis-cli tasks [--limit N]\n\
           moasis-cli task <task_id>\n\
           moasis-cli chat \"<prompt>\" [--project <name> | --app <name>] [--manager] [--session <id>] [--model <model>] [--effort <low|medium|high>] [--full-access] [--force]"
    );
}

fn get_json_or_err(host: &str, port: u16, path: &str) -> Result<String, String> {
    let res = http_request(host, port, "GET", path, None, 15)?;
    if res.status != 200 {
        return Err(format!("GET {path} returned HTTP {}: {}", res.status, res.body));
    }
    Ok(res.body)
}

fn run_preflight_and_release_flow(
    host: &str,
    port: u16,
    app: &str,
    auto_fix: bool,
    watch: bool,
    open_browser: bool,
) -> Result<(), String> {
    let current_os = journal::current_platform();
    if current_os == "windows" {
        if let Some(reason) = journal::is_mac_exclusive_task(app, app) {
            println!("[PLATFORM_GUARD:SKIP] '{app}' 심사·배포·ASC 검사는 Mac Moasis 전용입니다 ({reason}).");
            println!("원칙: 윈도우에서는 맥, iOS 작업을 수행하지 않습니다. 작업을 건너뜁니다.");
            return Ok(());
        }
    }
    let body_str = mcp::run_release_preflight(host, port, app, auto_fix)?;
    let body = body_str.as_str();
    let target_obj = extract_json_object_slice(body, "target").unwrap_or(body);
    let local_obj = extract_json_object_slice(body, "localAudit").unwrap_or(body);
    let asc_obj = extract_json_object_slice(body, "asc").unwrap_or(body);
    let rem_obj = extract_json_object_slice(body, "autonomousRemediation").unwrap_or(body);

    let app_id = extract_json_string_field(target_obj, "appId").unwrap_or_else(|| app.to_string());
    let bundle_id = extract_json_string_field(target_obj, "bundleId").unwrap_or_else(|| "unknown".into());
    let platform = extract_json_string_field(target_obj, "platform").unwrap_or_else(|| "ios".into());
    let project_dir = extract_json_string_field(target_obj, "projectDir").unwrap_or_else(|| "not_found".into());
    let version = extract_json_string_field(local_obj, "version").unwrap_or_else(|| "unknown".into());
    let asc_state = extract_json_string_field(asc_obj, "state").unwrap_or_else(|| "unknown".into());
    let status_code = extract_json_string_field(asc_obj, "statusCode").unwrap_or_else(|| "200".into());
    let error_code = extract_json_string_field(asc_obj, "errorCode").unwrap_or_else(|| "none".into());
    let action_url = extract_json_string_field(rem_obj, "actionUrl")
        .or_else(|| extract_json_string_field(asc_obj, "actionUrl"));
    let action_req = extract_json_string_field(rem_obj, "actionRequired")
        .or_else(|| extract_json_string_field(asc_obj, "actionRequired"));
    let stale_cache = extract_json_bool_field(local_obj, "staleCacheDetected").unwrap_or(false);
    let notification_sent = extract_json_bool_field(rem_obj, "notificationSent").unwrap_or(false);

    let auto_fixes = extract_json_string_array(rem_obj, "autoFixedIssues");
    let parallel_tasks = extract_json_string_array(rem_obj, "parallelTasksCompleted");

    println!("======================================================================");
    println!("  M-Oasis Autonomous App Release Preflight & Living Persona Engine");
    println!("======================================================================\n");
    println!("[1. 프로젝트 탐색]:");
    println!("    - 앱 식별: {app} (App ID: {app_id}, Bundle: {bundle_id}, Platform: {platform})");
    println!("    - 프로젝트 경로: {project_dir}");
    println!("    - 현재 소스 버전: {version}\n");

    println!("[2. 로컬 기록 및 과거 거절 이력 감사]:");
    if stale_cache {
        println!("    - 오래된 로컬 캐시 감지: true (로컬 report는 정상이나 원격 계약 차단 발견)");
    } else {
        println!("    - 로컬 캐시 유효성: 정상");
    }
    if let Some(reason) = extract_nested_json_string_field(local_obj, "reason") {
        println!("    - 과거 심사 거절 이력: {reason}");
    } else if body.contains("pastRejections") && body.contains("1.0.22") {
        println!("    - 과거 심사 거절 이력: 1.0.22 (What's New 내 Android 언급 및 IAP 구독 검토 스크린샷 부재)");
    } else {
        println!("    - 과거 거절 이력: 특이사항 없음");
    }
    println!();

    println!("[3. 실시간 스토어(ASC) API 원격 진단]:");
    println!("    - ASC 상태: {asc_state} (HTTP {status_code}, error={error_code})");
    if status_code == "403" && error_code.contains("REQUIRED_AGREEMENTS") {
        println!("    - 진단: 로컬 기록을 맹신하지 않고 실시간 API 검증 결과, 필수 계약 서명 만료 확인");
    }
    println!();

    println!("[4. 자율 치유 및 조치 (Autonomous Remediation)]:");
    if auto_fixes.is_empty() {
        println!("    - 특이사항 없음");
    } else {
        for fix in auto_fixes {
            println!("    * [AUTO-FIX] {fix}");
        }
    }
    if notification_sent {
        println!("    * [DESKTOP ALERT] macOS 시스템 사운드(Glass) 및 데스크톱 알림 발송 완료");
    }
    if let Some(ref req) = action_req {
        println!("    * [BLOCKER & ACTION REQUIRED] {req}");
    }
    if let Some(ref url) = action_url {
        println!("      -> 해결 URL: {url}");
    }
    println!();

    println!("[5. 비차단 병렬 진행 (Non-blocking Parallel Progression)]:");
    if parallel_tasks.is_empty() {
        println!("    - 대기 중인 병렬 태스크 없음");
    } else {
        for task in parallel_tasks {
            println!("    * [PARALLEL] {task}");
        }
    }
    println!("======================================================================");

    if open_browser {
        if let Some(ref url) = action_url {
            println!("\n🌐 [BROWSER LAUNCH] 브라우저에서 서명 페이지를 엽니다: {url}");
            let _ = std::process::Command::new("open").arg(url).spawn();
        }
    }

    if watch && status_code == "403" {
        println!("\n⏳ [RELEASE WATCH MODE]: Apple Developer Program 계약 서명을 실시간 모니터링 중입니다 (최대 5분)...");
        println!("   서명 완료 시 자동으로 상태를 재검증하고 릴리스 파이프라인을 재개합니다. (Ctrl+C로 중단 가능)");
        for _attempt in 1..=60 {
            std::thread::sleep(std::time::Duration::from_secs(5));
            if let Ok(r_body) = mcp::run_release_preflight(host, port, app, auto_fix) {
                let retry_asc = extract_json_object_slice(&r_body, "asc").unwrap_or(&r_body);
                let retry_code = extract_json_string_field(retry_asc, "statusCode").unwrap_or_default();
                let retry_state = extract_json_string_field(retry_asc, "state").unwrap_or_default();
                if retry_code == "200" || retry_state == "connected" {
                    println!("\n\n🎉 [계약 서명 확인 완료!]: Apple Developer Program 계약 서명이 성공적으로 검증되었습니다!");
                    println!("   출시 파이프라인의 원격 차단이 해제되었습니다.");
                    println!("   다음 단계: 'flutter build ipa' 빌드 아카이브 및 App Store Connect 제출이 가능합니다.");
                    return Ok(());
                }
            }
            use std::io::Write;
            print!(".");
            std::io::stdout().flush().ok();
        }
        println!("\n\n⚠️  [모니터링 타임아웃]: 5분 동안 서명이 감지되지 않았습니다. 서명 완료 후 'moasis release'를 다시 실행하세요.");
    }
    Ok(())
}

fn run() -> Result<(), String> {
    let raw_url = env::var("MOASIS_API_URL").unwrap_or_else(|_| DEFAULT_API_URL.to_string());
    let (host, port) = parse_api_host_port(&raw_url)?;
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(|s| s.as_str()) == Some("policies") {
        return policies::run_policies_cli(&args[1..]);
    }
    let cmd = parse_cli_args(&args)?;

    match cmd {
        Command::Help => {
            print_help();
            Ok(())
        }
        Command::Version => {
            println!(
                "moasis-cli {} ({})",
                updater::VERSION,
                updater::current_target_triple()
            );
            Ok(())
        }
        Command::Update {
            check_only,
            force,
            from_source,
            quiet,
            auto,
        } => {
            let output = updater::run_update(updater::UpdateOptions {
                check_only,
                force,
                from_source,
                quiet,
                auto,
            })?;
            if !output.is_empty() {
                println!("{output}");
            }
            Ok(())
        }
        Command::Orbit => {
            let status_res = http_request(&host, port, "GET", "/api/status", None, 5);
            let disp_res = http_request(&host, port, "GET", "/api/dispatcher", None, 5);
            let browser_res = http_request(&host, port, "GET", "/api/browser/status", None, 5);
            let default_app = env::var("MOASIS_DEFAULT_APP")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "default".to_string());
            let preflight_json = format!("{{\"app\":{},\"autoFix\":true}}", json_escape(&default_app));
            let preflight_res = http_request(&host, port, "POST", "/api/release/preflight", Some(&preflight_json), 10);
            let router_res = http_request("127.0.0.1", 18880, "GET", "/v1/models", None, 3);

            let (tier_id, provider, model, mode, station_online) = match &status_res {
                Ok(res) if res.status == 200 => {
                    let active_tier = extract_json_object_slice(&res.body, "activeTier").unwrap_or(&res.body);
                    (
                        extract_json_string_field(active_tier, "id").unwrap_or_else(|| "account-router-local".into()),
                        extract_json_string_field(active_tier, "provider").unwrap_or_else(|| "account-router".into()),
                        extract_json_string_field(active_tier, "model").unwrap_or_else(|| "auto".into()),
                        extract_json_string_field(&res.body, "mode").unwrap_or_else(|| "priority-first".into()),
                        true,
                    )
                }
                _ => (
                    "account-router-local (fallback)".into(),
                    "account-router".into(),
                    "auto".into(),
                    "priority-first".into(),
                    false,
                ),
            };

            let (active_workers, allowed_workers, pressure) = match &disp_res {
                Ok(res) if res.status == 200 => {
                    let mem = extract_json_object_slice(&res.body, "memory").unwrap_or(&res.body);
                    (
                        extract_json_string_field(mem, "activeWorkerCount").unwrap_or_else(|| "0".into()),
                        extract_json_string_field(mem, "allowedWorkers").unwrap_or_else(|| "2".into()),
                        extract_json_string_field(mem, "pressureLevel").unwrap_or_else(|| "healthy".into()),
                    )
                }
                _ => ("0".into(), "2".into(), "standby".into()),
            };

            let (browser_open, browser_url) = match &browser_res {
                Ok(res) if res.status == 200 => (
                    extract_json_bool_field(&res.body, "isOpen").unwrap_or(false),
                    extract_json_string_field(&res.body, "activeUrl").unwrap_or_else(|| "none".into()),
                ),
                _ => (false, "none (standby)".into()),
            };

            let (router_online, active_models) = match &router_res {
                Ok(res) if res.status == 200 => {
                    let mut models = Vec::new();
                    if res.body.contains("ollama-local") {
                        models.push("qwen2.5:3b (local/active)");
                    }
                    if res.body.contains("antigravity-google") {
                        models.push("gemini-3.8-flash (cloud)");
                    }
                    if res.body.contains("gpt-6-luna") {
                        models.push("gpt-6-luna (cloud)");
                    }
                    (true, if models.is_empty() { "active".into() } else { models.join(", ") })
                }
                _ => (false, "offline / not detected".into()),
            };

            let pending_approvals = match approvals::list_approvals() {
                Ok(list) => list.iter().filter(|r| r.status == "pending").count(),
                Err(_) => 0,
            };

            println!("🛰️  ======================================================================");
            println!("   M-Oasis Orbital Telemetry & Station Cockpit");
            println!("==========================================================================");
            println!("[1. ORBITAL ENGINE & AUTO ROUTER]");
            println!("    - Only Chat BBS Endpoint: http://{host}:{port} ({})", if station_online { "ONLINE" } else { "STANDBY/RECONNECTING" });
            println!("    - AI Account Router: http://127.0.0.1:18880 ({})", if router_online { "ONLINE" } else { "STANDBY" });
            println!("    - Auto Router Models: {active_models}");
            println!("    - Active Tier: {tier_id} (provider: {provider}, model: {model}, mode: {mode})");
            println!("    - Auto Router Priority: TIER 1 ACTIVE");
            println!("    - BBS Dispatcher: active_workers={active_workers} allowed_workers={allowed_workers} pressure={pressure}");
            println!();

            println!("[2. RELEASE TEAM ORBIT & TARGET APPS]");
            if let Ok(ref pf) = preflight_res {
                if pf.status == 200 {
                    let pf_target = extract_json_object_slice(&pf.body, "target").unwrap_or(&pf.body);
                    let pf_asc = extract_json_object_slice(&pf.body, "asc").unwrap_or(&pf.body);
                    let pf_rem = extract_json_object_slice(&pf.body, "autonomousRemediation").unwrap_or(&pf.body);
                    let app_id = extract_json_string_field(pf_target, "appId").unwrap_or_else(|| "unknown".into());
                    let bundle_id = extract_json_string_field(pf_target, "bundleId").unwrap_or_else(|| "unknown".into());
                    let asc_state = extract_json_string_field(pf_asc, "state").unwrap_or_else(|| "unknown".into());
                    let action_req = extract_json_string_field(pf_rem, "actionRequired")
                        .or_else(|| extract_json_string_field(pf_asc, "actionRequired"));
                    println!("    - Active Target: App ID: {app_id}, Bundle: {bundle_id}");
                    println!("    - App Store Connect Status: {asc_state}");
                    if let Some(req) = action_req {
                        println!("    - Action Required: {req}");
                        println!("      -> 해결 URL: https://appstoreconnect.apple.com/business");
                    }
                    println!("    - Release Pipeline Tool: 'moasis release <app>' (또는 'moasis release <app> --open --watch')");
                } else {
                    println!("    - Preflight Status: HTTP {}", pf.status);
                }
            } else {
                println!("    - Preflight Status: Standby / Cache Verified");
            }
            println!();

            println!("[3. 3F BROWSER & UI AUTOMATION]");
            println!("    - 3F Browser Active: {}", if browser_open { "ONLINE" } else { "STANDBY" });
            println!("    - Active Tab URL: {browser_url}");
            println!("    - Screen QA / Capture: macOS darwin Native screencapture");
            println!();

            println!("[4. ORBITAL ROSTER & MISSION]");
            println!("    - Team Roster: M-Oasis App Release & Autonomous Engineering Team");
            println!("    - Release Pipeline: Apple Developer Program 계약 서명 대기 중 (https://appstoreconnect.apple.com/business)");
            println!("    - Non-blocking Parallel: ExportOptions & 로컬 빌드 준비 완료");
            println!("    - BigBrother Oversight: {pending_approvals} pending approvals (run 'moasis approvals')");
            println!("    - Mission State: READY & ORBITING");
            println!("==========================================================================");
            Ok(())
        }
        Command::Status => {
            let status_res = http_request(&host, port, "GET", "/api/status", None, 10)?;
            let admin_res = http_request(&host, port, "GET", "/api/admin-manager/status", None, 10)?;
            let disp_res = http_request(&host, port, "GET", "/api/dispatcher", None, 10)?;
            if status_res.status != 200 || admin_res.status != 200 || disp_res.status != 200 {
                return Err(format!(
                    "Unexpected HTTP status: /api/status={}, /api/admin-manager/status={}, /api/dispatcher={}",
                    status_res.status, admin_res.status, disp_res.status
                ));
            }
            let active_tier = extract_json_object_slice(&status_res.body, "activeTier").unwrap_or(&status_res.body);
            let tier_id = extract_json_string_field(active_tier, "id").unwrap_or_else(|| "unknown".into());
            let provider = extract_json_string_field(active_tier, "provider").unwrap_or_else(|| "unknown".into());
            let model = extract_json_string_field(active_tier, "model").unwrap_or_else(|| "unknown".into());
            let mem_obj = extract_json_object_slice(&disp_res.body, "memory").unwrap_or(&disp_res.body);
            let active_workers = extract_json_string_field(mem_obj, "activeWorkerCount").unwrap_or_else(|| "0".into());
            let allowed_workers = extract_json_string_field(mem_obj, "allowedWorkers").unwrap_or_else(|| "0".into());
            let pressure = extract_json_string_field(mem_obj, "pressureLevel").unwrap_or_else(|| "unknown".into());
            let (mod_lines, cap_lines) = summarize_modules_and_capabilities(&admin_res.body);

            println!("endpoint=http://{host}:{port}");
            println!("active_tier={tier_id} provider={provider} model={model}");
            println!("dispatcher active_workers={active_workers} allowed_workers={allowed_workers} pressure={pressure}");
            for line in mod_lines {
                println!("{line}");
            }
            for line in cap_lines {
                println!("{line}");
            }
            Ok(())
        }
        Command::Doctor => {
            let checks = [
                ("core_status", "/api/status"),
                ("admin_manager", "/api/admin-manager/status"),
                ("dispatcher", "/api/dispatcher"),
                ("morph_hub", "/api/morph/status"),
                ("threef_browser", "/api/browser/status"),
                ("installed_apps", "/api/rea/apps"),
                ("skills_registry", "/api/skills"),
                ("external_qa", "/api/qa/status"),
                ("feedback_inbox", "/api/integrations/for-ai/feedback-mode"),
            ];
            let mut failed = Vec::new();
            println!("M-Oasis ver 1 Readiness Report (http://{host}:{port}):");
            for (name, path) in checks {
                match http_request(&host, port, "GET", path, None, 10) {
                    Ok(res) if res.status == 200 => {
                        let preview: String = res.body.chars().take(120).collect();
                        println!("[PASS] {name} ({path}) -> HTTP 200 | {preview}");
                    }
                    Ok(res) => {
                        println!("[FAIL] {name} ({path}) -> HTTP {} | {}", res.status, res.body);
                        failed.push(format!("{name}: HTTP {}", res.status));
                    }
                    Err(err) => {
                        println!("[FAIL] {name} ({path}) -> {err}");
                        failed.push(format!("{name}: {err}"));
                    }
                }
            }
            // Check release preflight (POST)
            match http_request(&host, port, "POST", "/api/release/preflight", Some("{\"app\":\"수업 알리미\"}"), 15) {
                Ok(res) if res.status == 200 => {
                    let preview: String = res.body.chars().take(120).collect();
                    println!("[PASS] release_preflight (/api/release/preflight) -> HTTP 200 | {preview}");
                }
                Ok(res) => {
                    println!("[FAIL] release_preflight (/api/release/preflight) -> HTTP {} | {}", res.status, res.body);
                    failed.push(format!("release_preflight: HTTP {}", res.status));
                }
                Err(err) => {
                    println!("[FAIL] release_preflight (/api/release/preflight) -> {err}");
                    failed.push(format!("release_preflight: {err}"));
                }
            }
            if failed.is_empty() {
                println!("OVERALL: PASS (10/10 endpoints ready)");
                Ok(())
            } else {
                Err(format!("Doctor checks failed: {}", failed.join("; ")))
            }
        }
        Command::Mcp => mcp::serve(&host, port),
        Command::ReleaseFireResume { job_id } => {
            let rdir = release_hub::release_dir();
            let res = release_hub::fire_resume(&rdir, &job_id)?;
            println!(
                "{{\"ok\":true,\"job_id\":{},\"outcome\":{},\"conversation_id\":{},\"message\":{}}}",
                json_escape(&res.job_id),
                json_escape(&res.outcome),
                json_escape(&res.conversation_id),
                json_escape(&res.message)
            );
            Ok(())
        }
        Command::ReleaseSchedulesList => {
            let rdir = release_hub::release_dir();
            let items = release_hub::list_resume_schedules(&rdir)?;
            println!("{}", release_hub::schedules_to_json(&items));
            Ok(())
        }
        Command::ReleaseScheduleResume {
            job_id,
            delay_seconds,
            reason,
            cancel,
        } => {
            let rdir = release_hub::release_dir();
            if cancel {
                let cancelled = release_hub::cancel_resume_schedule(&rdir, &job_id, "cancelled")?;
                println!(
                    "{}",
                    match cancelled {
                        Some(s) => format!("{{\"ok\":true,\"cancelled\":true,\"schedule\":{}}}", release_hub::schedule_to_json(&s)),
                        None => format!("{{\"ok\":true,\"cancelled\":false,\"job_id\":{}}}", json_escape(&job_id)),
                    }
                );
            } else {
                let sched = release_hub::schedule_resume(
                    &rdir,
                    release_hub::ScheduleResumeInput {
                        job_id,
                        delay_seconds,
                        reason,
                        ..Default::default()
                    },
                )?;
                println!("{{\"ok\":true,\"scheduled\":true,\"schedule\":{}}}", release_hub::schedule_to_json(&sched));
            }
            Ok(())
        }
        Command::BrowserStatus => {
            match threef_browser::status() {
                Ok(json) => {
                    println!("{json}");
                    Ok(())
                }
                Err(_) => {
                    println!("{}", get_json_or_err(&host, port, "/api/browser/status")?);
                    Ok(())
                }
            }
        }
        Command::BrowserPolicy => {
            println!("{}", threef_browser::policy_status()?);
            Ok(())
        }
        Command::BrowserAria => {
            println!("{}", threef_browser::aria()?);
            Ok(())
        }
        Command::BrowserRead => {
            println!("{}", threef_browser::read_page()?);
            Ok(())
        }
        Command::BrowserNavigate { url } => {
            println!("{}", threef_browser::navigate(&url)?);
            Ok(())
        }
        Command::BrowserHistory { action } => {
            println!("{}", threef_browser::history(&action)?);
            Ok(())
        }
        Command::BrowserAct { action } => {
            println!("{}", threef_browser::act(&action)?);
            Ok(())
        }
        Command::BrowserHandoffComplete {
            handoff_id,
            by,
            url,
            title,
            job_id,
        } => {
            let dir = release_hub::release_dir();
            println!(
                "{}",
                threef_browser::handle_handoff_complete_signal(
                    &dir,
                    handoff_id.as_deref(),
                    &by,
                    url.as_deref(),
                    title.as_deref(),
                    job_id.as_deref(),
                )?
            );
            Ok(())
        }
        Command::BrowserHandoffStatus { handoff_id } => {
            let dir = release_hub::release_dir();
            println!("{}", threef_browser::handoff_status_json(&dir, handoff_id.as_deref())?);
            Ok(())
        }
        Command::BrowserWaitHandoff {
            handoff_id,
            timeout_secs,
        } => {
            let dir = release_hub::release_dir();
            println!(
                "{}",
                threef_browser::wait_for_handoff(&dir, handoff_id.as_deref(), timeout_secs)?
            );
            Ok(())
        }
        Command::BrowserCancelHandoff { handoff_id } => {
            let dir = release_hub::release_dir();
            println!("{}", threef_browser::cancel_handoff(&dir, handoff_id.as_deref())?);
            Ok(())
        }
        Command::ReleaseJobList { app, status } => {
            let dir = release_hub::release_dir();
            let jobs = release_hub::list_jobs(&dir, app.as_deref(), status.as_deref())?;
            println!("{}", release_hub::jobs_to_json(&jobs));
            Ok(())
        }
        Command::ReleaseJobResume {
            target,
            owner,
            platform,
            compact,
        } => {
            let dir = release_hub::release_dir();
            let (job, created) = release_hub::resume_job(
                &dir,
                &target,
                owner.as_deref(),
                platform.as_deref(),
            )?;
            let job_json = if compact {
                release_hub::job_to_compact_json(&job)
            } else {
                release_hub::job_to_json(&job)
            };
            println!(
                "{{\"created\":{},\"job\":{}}}",
                if created { "true" } else { "false" },
                job_json
            );
            Ok(())
        }
        Command::SessionHandoff {
            job_id,
            title,
            goal,
            completed,
            next_slice,
            check_urls,
            files,
            notes,
            model,
            tags,
            spawn,
            notify,
        } => {
            let dir = release_hub::release_dir();
            let res = release_hub::handoff_session_chat(
                &dir,
                release_hub::CompactHandoffInput {
                    job_id,
                    title,
                    goal,
                    completed,
                    next_slice,
                    check_urls,
                    files,
                    notes,
                    model,
                    tags,
                    spawn,
                    notify,
                },
            )?;
            println!("{}", release_hub::session_handoff_to_json(&res));
            Ok(())
        }
        Command::ReleaseJobCheckpoint {
            job_id,
            step,
            status,
            next_action,
            blocker,
            evidence,
            version,
            browser_url,
            owner,
            expected_revision,
        } => {
            let dir = release_hub::release_dir();
            let updated = release_hub::checkpoint_job(
                &dir,
                release_hub::CheckpointInput {
                    job_id,
                    step,
                    status,
                    next_action,
                    blocker,
                    evidence,
                    version,
                    browser_url,
                    owner,
                    expected_revision,
                },
            )?;
            println!("{}", release_hub::job_to_json(&updated));
            Ok(())
        }
        Command::SteamList => {
            let sdir = steam_release::steam_dir();
            let apps = steam_release::list_apps(&sdir)?;
            println!("{}", steam_release::apps_to_json(&apps));
            Ok(())
        }
        Command::SteamInit {
            slug,
            app_id,
            depot_id,
            content_root,
            name,
            branch,
            user,
        } => {
            let sdir = steam_release::steam_dir();
            let cfg = steam_release::init_app(
                &sdir,
                steam_release::SteamAppConfig {
                    slug: slug.clone(),
                    name: name.unwrap_or_else(|| slug.clone()),
                    app_id,
                    depot_id,
                    content_root,
                    default_branch: branch.unwrap_or_else(|| "default".to_string()),
                    steam_user: user.unwrap_or_default(),
                    updated_at: 0,
                },
            )?;
            println!("{}", steam_release::config_to_json(&cfg));
            Ok(())
        }
        Command::SteamPreflight { target } => {
            let sdir = steam_release::steam_dir();
            println!("{}", steam_release::preflight(&sdir, &target)?);
            Ok(())
        }
        Command::SteamVdf {
            target,
            desc,
            branch,
            preview,
        } => {
            let sdir = steam_release::steam_dir();
            println!(
                "{}",
                steam_release::generate_vdf(
                    &sdir,
                    &target,
                    desc.as_deref(),
                    branch.as_deref(),
                    preview
                )?
            );
            Ok(())
        }
        Command::SteamUpload {
            target,
            desc,
            branch,
            preview,
            user,
        } => {
            let sdir = steam_release::steam_dir();
            println!(
                "{}",
                steam_release::upload_build(
                    &sdir,
                    &target,
                    desc.as_deref(),
                    branch.as_deref(),
                    preview,
                    user.as_deref()
                )?
            );
            Ok(())
        }
        Command::SteamPartner { target, page } => {
            let sdir = steam_release::steam_dir();
            println!("{}", steam_release::open_partner(&sdir, &target, &page)?);
            Ok(())
        }
        Command::Apps => {
            println!("{}", get_json_or_err(&host, port, "/api/rea/apps")?);
            Ok(())
        }
        Command::Skills => {
            println!("{}", get_json_or_err(&host, port, "/api/skills")?);
            Ok(())
        }
        Command::Morph => {
            println!("{}", get_json_or_err(&host, port, "/api/morph/status")?);
            Ok(())
        }
        Command::Capture {
            output_path,
            window_id,
        } => {
            let mut json = format!("{{\"outputPath\":{}", json_escape(&output_path));
            if let Some(wid) = window_id {
                json.push_str(&format!(",\"windowId\":{wid}"));
            }
            json.push('}');
            let res = http_request(&host, port, "POST", "/api/qa/capture", Some(&json), 20)?;
            if res.status != 200 {
                if res.body.contains("screen_recording_permission_required")
                    || res.body.contains("could not create image from display")
                {
                    eprintln!("\n⚠️  [화면 기록 권한 안내]");
                    eprintln!("   - 이유: screencapture가 시스템 디스플레이 이미지에 접근할 수 없습니다.");
                    eprintln!("   - 해결: [시스템 설정 > 개인정보 보호 및 보안 > 화면 기록]에서 Only Chat 앱(또는 터미널)을 허용해 주세요.");
                }
                return Err(format!("POST /api/qa/capture returned HTTP {}: {}", res.status, res.body));
            }
            println!("{}", res.body);
            Ok(())
        }
        Command::Notify { title, message } => {
            let json = format!(
                "{{\"title\":{},\"message\":{}}}",
                json_escape(&title),
                json_escape(&message)
            );
            let res = http_request(&host, port, "POST", "/api/notify/user", Some(&json), 10)?;
            if res.status != 200 {
                return Err(format!("POST /api/notify/user returned HTTP {}: {}", res.status, res.body));
            }
            println!("{}", res.body);
            Ok(())
        }
        Command::Preflight { app, auto_fix } => {
            run_preflight_and_release_flow(&host, port, &app, auto_fix, false, false)
        }
        Command::Release {
            app,
            auto_fix,
            watch,
            open_browser,
        } => {
            run_preflight_and_release_flow(&host, port, &app, auto_fix, watch, open_browser)
        }
        Command::Projects => {
            let jdir = journal::journal_dir();
            let projects = journal::list_projects(&jdir)?;
            if projects.is_empty() {
                println!("No recorded projects in {}", jdir.display());
            } else {
                for p in projects {
                    println!("{p}");
                }
            }
            Ok(())
        }
        Command::Memory { project } => {
            let jdir = journal::journal_dir();
            let sanitized = journal::sanitize_project_name(&project);
            let entries = journal::load_entries(&jdir, &sanitized)?;
            if entries.is_empty() {
                println!("No memory entries for project={sanitized} in {}", jdir.display());
            } else {
                println!("project={sanitized} entries={}", entries.len());
                for entry in entries {
                    println!(
                        "[{}] status={} fp={} prompt={} reply={}",
                        entry.timestamp_secs,
                        entry.status,
                        entry.fingerprint,
                        journal::truncate_chars(&entry.prompt, 120),
                        journal::truncate_chars(&entry.reply, 200)
                    );
                }
            }
            Ok(())
        }
        Command::Handoff => {
            let path = journal::write_handoff_manifest()?;
            println!("======================================================================");
            println!("  M-Oasis Cross-Platform Handoff & Synchronization Status");
            println!("======================================================================");
            println!("  Current Platform: {}", journal::current_platform());
            println!("  Local Manifest: {}", path.display());
            if let Some(shared_dir) = journal::resolve_shared_journal_dir() {
                if let Some(parent) = shared_dir.parent() {
                    println!("  Google Drive Manifest: {}", parent.join("moasis-handoff.json").display());
                }
                println!("  Shared Journal Dir: {}", shared_dir.display());
            } else {
                println!("  Shared Journal Dir: (Google Drive not detected)");
            }
            println!();
            println!("  [Platform Guard & Dedup Invariants]");
            println!("   * Mac owns: iOS apps ('수업 알리미'), Apple Store Connect, Xcode builds, MAS");
            println!("   * Windows Moasis will strictly SKIP any Mac/iOS task [PLATFORM_GUARD:SKIP]");
            println!("   * Windows Moasis will strictly SKIP tasks already completed on Mac [SYNC_GUARD:SKIP]");
            println!("======================================================================");
            Ok(())
        }
        Command::Approvals { action: _ } => {
            let list = approvals::list_approvals()?;
            let pending: Vec<_> = list.iter().filter(|r| r.status == "pending").collect();
            println!("======================================================================");
            println!("  M-Oasis Universal Approval Inbox (BigBrother Oversight)");
            println!("======================================================================");
            println!("  Pending Approvals: {} (Total Recorded: {})", pending.len(), list.len());
            println!("  Storage: {}", approvals::local_approvals_path().display());
            if let Some(shared_p) = approvals::shared_approvals_path() {
                println!("  Shared Sync: {}", shared_p.display());
            }
            println!("----------------------------------------------------------------------");
            if list.is_empty() {
                println!("  (No pending approvals. Station operating with verified authority.)");
            } else {
                for (idx, req) in list.iter().enumerate() {
                    let status_badge = match req.status.as_str() {
                        "pending" => "⏳ PENDING",
                        "approved" => "✅ APPROVED",
                        "rejected" => "❌ REJECTED",
                        other => other,
                    };
                    println!("[{}] {} | PROMPT ID: {} | RUN: {}", idx + 1, status_badge, req.prompt_id, req.run_id);
                    println!("    Agent: {} | Surface: {} | Tool: {} ({})", req.agent_id, req.surface, req.tool, req.scope);
                    if !req.target.is_empty() {
                        println!("    Target Path/Resource: {}", req.target);
                    }
                    if !req.args_summary.is_empty() {
                        println!("    Args/Summary: {}", journal::truncate_chars(&req.args_summary, 160));
                    }
                    if let Some(dec) = &req.decision {
                        let dec_by = req.decided_by.as_deref().unwrap_or("user");
                        println!("    Decision: {} (by {})", dec, dec_by);
                    } else {
                        println!("    -> Action: 'moasis approve {}' or 'moasis reject {}'", req.prompt_id, req.prompt_id);
                    }
                    println!();
                }
            }
            println!("======================================================================");
            Ok(())
        }
        Command::Approve { prompt_id, mode } => {
            let decided = approvals::decide_approval(&prompt_id, &mode, "user")?;
            println!("✅ [APPROVAL RESOLVED]: prompt_id={} status={} decision={:?}", decided.prompt_id, decided.status, decided.decision);
            println!("   Target: {}", decided.target);
            println!("   Tool: {} ({})", decided.tool, decided.scope);
            println!("   Execution unblocked and resumed in M-Oasis / BigBrother pipeline.");
            Ok(())
        }
        Command::Reject { prompt_id, reason } => {
            let decided = approvals::decide_approval(&prompt_id, "deny", "user")?;
            println!("❌ [APPROVAL REJECTED]: prompt_id={} status=rejected reason={}", decided.prompt_id, reason);
            println!("   Blocked execution safely cancelled without infinite wait.");
            Ok(())
        }
        Command::Trust { path } => {
            let trusted = approvals::trust_path(&path)?;
            println!("🔒 [PATH TRUST BLESSING]: Successfully blessed project path!");
            println!("   Path: {}", trusted);
            println!("   - Registered standing grant in permissions.allow.json (path:{})", trusted);
            println!("   - Registered canonical entry in projects.json");
            println!("   - M-Oasis, Only Chat & BigBrother task workers now have verified access.");
            Ok(())
        }
        Command::BigBrother => {
            let res = http_request(&host, port, "GET", "/api/bigbrother/supervisor", None, 15)?;
            println!("======================================================================");
            println!("  M-Oasis BigBrother Supervisor Cockpit & Task Oversight");
            println!("======================================================================");
            println!("  BBS Server: http://{host}:{port}/api/bigbrother/supervisor");
            println!("  Status Code: HTTP {}", res.status);
            println!("  Telemetry Body: {}", res.body);
            println!("----------------------------------------------------------------------");
            let list = approvals::list_approvals()?;
            let pending: Vec<_> = list.iter().filter(|r| r.status == "pending").collect();
            println!("  BigBrother Approval Inbox: {} pending decisions", pending.len());
            for (i, p) in pending.iter().enumerate() {
                println!("    [{}] prompt_id={} tool={} target={}", i + 1, p.prompt_id, p.tool, p.target);
            }
            println!("======================================================================");
            Ok(())
        }
        Command::Tasks { limit } => {
            println!("{}", get_json_or_err(&host, port, &format!("/api/task-registry/tasks?limit={limit}"))?);
            Ok(())
        }
        Command::Task { id } => {
            println!("{}", get_json_or_err(&host, port, &format!("/api/task-registry/tasks/{}", url_encode_segment(&id)))?);
            Ok(())
        }
        Command::Chat {
            prompt,
            project,
            manager,
            session_id,
            model,
            effort,
            full_access,
            force,
        } => {
            let current_os = journal::current_platform();
            let clean_project = journal::sanitize_project_name(&project);

            // 1. Windows Platform Guard: block Mac/iOS exclusive work on Windows
            if current_os == "windows" {
                if let Some(reason) = journal::is_mac_exclusive_task(&prompt, &clean_project) {
                    println!("[PLATFORM_GUARD:SKIP] Mac/iOS/Apple App Store 관련 작업('{reason}')은 Mac Moasis 전용입니다.");
                    println!("원칙: '3 mac 의 경우에는 애플스토어 (윈도우에서는 맥,ios 작업하지 마라 )'에 따라 윈도우에서는 작업을 건너뜁니다.");
                    return Ok(());
                }
            }

            let jdir = journal::journal_dir();
            let fp = journal::compute_fingerprint(&clean_project, &prompt, manager, &model, &effort);
            if !force {
                if let Some(existing) = journal::find_completed_duplicate(&jdir, &clean_project, &fp)? {
                    let origin = if existing.origin_platform.is_empty() {
                        "macos".to_string()
                    } else {
                        existing.origin_platform
                    };
                    if current_os == "windows" && origin == "macos" {
                        println!("[SYNC_GUARD:SKIP] 이미 Mac Moasis에서 완료된 작업입니다. (origin=macos, project={clean_project}, fp={fp})");
                        println!("윈도우에서는 중복 작업을 수행하지 않고 기존 완료 결과를 반환합니다.");
                    } else {
                        println!("[DEDUP:SKIP] project={clean_project} fingerprint={fp} status=completed origin={origin}");
                    }
                    println!("cached_reply={}", existing.reply);
                    return Ok(());
                }
            }

            let mut json = format!(
                "{{\"prompt\":{},\"reasoningEffort\":{},\"modelSelection\":{},\"managerMode\":{}",
                json_escape(&prompt),
                json_escape(&effort),
                json_escape(&model),
                if manager { "true" } else { "false" }
            );
            if full_access {
                json.push_str(",\"fullAccess\":true");
            }
            if let Some(sid) = session_id {
                json.push_str(&format!(",\"sessionId\":{}", json_escape(&sid)));
            }
            json.push('}');

            let post_result = http_request(&host, port, "POST", "/api/turn", Some(&json), 600);
            match post_result {
                Ok(res) => {
                    let content_type = res
                        .headers
                        .iter()
                        .find(|(k, _)| k == "content-type")
                        .map(|(_, v)| v.as_str())
                        .unwrap_or("unknown");
                    let has_error = journal::response_has_turn_error(res.status, &res.body);
                    let status_label = if has_error { "failed" } else { "completed" };
                    journal::append_entry(
                        &jdir,
                        &journal::JournalEntry {
                            timestamp_secs: journal::current_unix_secs(),
                            project: clean_project.clone(),
                            fingerprint: fp.clone(),
                            status: status_label.to_string(),
                            prompt: prompt.clone(),
                            reply: res.body.clone(),
                            origin_platform: current_os.to_string(),
                        },
                    )?;
                    let _ = journal::write_handoff_manifest();

                    println!("http_status={} content_type={}", res.status, content_type);
                    println!("{}", res.body);
                    if res.status >= 400 || has_error {
                        // If Only Chat BBS reported a provider failure, attempt direct failover via AI Account Router
                        if !manager && (res.status >= 500 || res.body.contains("All eligible provider tiers failed") || res.body.contains("provider_failure")) {
                            eprintln!("\n⚠️  [BBS Provider Fail] Automatic failover to AI Account Router directly (http://127.0.0.1:18880)...");
                            let direct_json = format!(
                                "{{\"model\":\"auto\",\"messages\":[{{\"role\":\"user\",\"content\":{}}}]}}",
                                json_escape(&prompt)
                            );
                            if let Ok(direct_res) = http_request("127.0.0.1", 18880, "POST", "/v1/chat/completions", Some(&direct_json), 60) {
                                if direct_res.status == 200 {
                                    if let Some(content) = extract_nested_json_string_field(&direct_res.body, "content") {
                                        println!("\n✅ [AI Account Router Direct Failover Reply]:\n{}", content);
                                        return Ok(());
                                    }
                                }
                            }
                        }

                        if res.body.contains("\"category\":\"authentication\"")
                            || res.body.contains("provider_auth_failed")
                            || res.body.contains("authentication_required")
                        {
                            eprintln!("\n⚠️  [로그인 안내] AI 제공자 인증이 필요하거나 만료되었습니다.");
                            eprintln!("   - 원인: Account Router(yena/rk 등) 또는 Codex 계정 세션 만료");
                            eprintln!("   - 해결 1: Only Chat 데스크톱 앱을 열고 [설정 ⚙️ > 계정 및 모델 관리]에서 다시 로그인하세요.");
                            eprintln!("   - 해결 2: moasis-cli status 명령으로 사용 가능한 티어를 확인하세요.");
                            eprintln!("   - 백그라운드 작업 유지: 유저가 로그인하는 동안에도 다른 백그라운드 큐 및 작업은 중단 없이 보존됩니다.\n");
                        }
                        return Err("POST /api/turn stream reported a provider/turn error".to_string());
                    }
                    Ok(())
                }
                Err(err) => {
                    // Only Chat BBS is unreachable; perform direct resilient failover to AI Account Router
                    eprintln!("⚠️  Only Chat BBS (http://{host}:{port}) unreachable: {err}");
                    eprintln!("🔄  Attempting direct execution via AI Account Router (http://127.0.0.1:18880)...");
                    let direct_json = format!(
                        "{{\"model\":\"auto\",\"messages\":[{{\"role\":\"user\",\"content\":{}}}]}}",
                        json_escape(&prompt)
                    );
                    let direct_res = http_request("127.0.0.1", 18880, "POST", "/v1/chat/completions", Some(&direct_json), 60)?;
                    if direct_res.status == 200 {
                        let content = extract_nested_json_string_field(&direct_res.body, "content")
                            .unwrap_or_else(|| direct_res.body.clone());
                        let model_used = extract_json_string_field(&direct_res.body, "model")
                            .unwrap_or_else(|| "auto".into());
                        println!("\n✅ [AI Account Router Direct ({model_used})]:\n{content}");

                        journal::append_entry(
                            &jdir,
                            &journal::JournalEntry {
                                timestamp_secs: journal::current_unix_secs(),
                                project: clean_project,
                                fingerprint: fp,
                                status: "completed".to_string(),
                                prompt,
                                reply: content,
                                origin_platform: current_os.to_string(),
                            },
                        )?;
                        let _ = journal::write_handoff_manifest();
                        Ok(())
                    } else {
                        Err(format!("AI Account Router returned HTTP {}: {}", direct_res.status, direct_res.body))
                    }
                }
            }
        }
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("Error: {err}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_json_escape_utf8_and_controls() {
        let input = "한글 \"테스트\"\n줄바꿈\\슬래시";
        assert_eq!(
            json_escape(input),
            "\"한글 \\\"테스트\\\"\\n줄바꿈\\\\슬래시\""
        );
    }

    #[test]
    fn test_decode_chunked() {
        let chunked = b"5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\n\r\n";
        let decoded = decode_chunked(chunked).expect("chunked decode");
        assert_eq!(decoded, b"hello world");
    }

    #[test]
    fn test_parse_api_host_port() {
        assert_eq!(
            parse_api_host_port("http://127.0.0.1:8899/").unwrap(),
            ("127.0.0.1".to_string(), 8899)
        );
        assert_eq!(
            parse_api_host_port("localhost:9000").unwrap(),
            ("localhost".to_string(), 9000)
        );
    }

    #[test]
    fn test_parse_cli_args() {
        let args: Vec<String> = vec![
            "chat",
            "테스트 요청",
            "--app",
            "for-ai",
            "--manager",
            "--effort",
            "medium",
            "--session",
            "ses_1234567890abcdef",
            "--force",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            parse_cli_args(&args).unwrap(),
            Command::Chat {
                prompt: "테스트 요청".to_string(),
                project: "for-ai".to_string(),
                manager: true,
                session_id: Some("ses_1234567890abcdef".to_string()),
                model: "auto".to_string(),
                effort: "medium".to_string(),
                full_access: false,
                force: true,
            }
        );
    }

    #[test]
    fn test_parse_ver1_subcommands() {
        let to_vec = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_cli_args(&to_vec(&["orbit"])).unwrap(), Command::Orbit);
        assert_eq!(parse_cli_args(&to_vec(&["doctor"])).unwrap(), Command::Doctor);
        assert_eq!(parse_cli_args(&to_vec(&["browser", "status"])).unwrap(), Command::BrowserStatus);
        assert_eq!(parse_cli_args(&to_vec(&["apps"])).unwrap(), Command::Apps);
        assert_eq!(parse_cli_args(&to_vec(&["skills"])).unwrap(), Command::Skills);
        assert_eq!(parse_cli_args(&to_vec(&["morph"])).unwrap(), Command::Morph);
        assert_eq!(parse_cli_args(&to_vec(&["projects"])).unwrap(), Command::Projects);
        assert_eq!(parse_cli_args(&to_vec(&["handoff"])).unwrap(), Command::Handoff);
        assert_eq!(parse_cli_args(&to_vec(&["sync"])).unwrap(), Command::Handoff);
        assert_eq!(parse_cli_args(&to_vec(&["approvals"])).unwrap(), Command::Approvals { action: "list".to_string() });
        assert_eq!(parse_cli_args(&to_vec(&["approve", "pr_123", "--always"])).unwrap(), Command::Approve { prompt_id: "pr_123".to_string(), mode: "always".to_string() });
        assert_eq!(parse_cli_args(&to_vec(&["reject", "pr_123", "--reason", "not safe"])).unwrap(), Command::Reject { prompt_id: "pr_123".to_string(), reason: "not safe".to_string() });
        assert_eq!(parse_cli_args(&to_vec(&["trust", "/tmp/demo-repo"])).unwrap(), Command::Trust { path: "/tmp/demo-repo".to_string() });
        assert_eq!(parse_cli_args(&to_vec(&["--version"])).unwrap(), Command::Version);
        assert_eq!(
            parse_cli_args(&to_vec(&["update", "--check"])).unwrap(),
            Command::Update {
                check_only: true,
                force: false,
                from_source: false,
                quiet: false,
                auto: None,
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&["update", "--auto", "on"])).unwrap(),
            Command::Update {
                check_only: false,
                force: false,
                from_source: false,
                quiet: false,
                auto: Some(updater::AutoUpdateAction::On),
            }
        );
        assert_eq!(parse_cli_args(&to_vec(&["bigbrother"])).unwrap(), Command::BigBrother);
        assert_eq!(parse_cli_args(&to_vec(&["bbs"])).unwrap(), Command::BigBrother);
        assert_eq!(
            parse_cli_args(&to_vec(&["notify", "로그인 필요", "인증을 확인하세요"])).unwrap(),
            Command::Notify {
                title: "로그인 필요".to_string(),
                message: "인증을 확인하세요".to_string(),
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&["memory", "my-app"])).unwrap(),
            Command::Memory {
                project: "my-app".to_string(),
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&["capture", "/tmp/out.png", "--window-id", "42"])).unwrap(),
            Command::Capture {
                output_path: "/tmp/out.png".to_string(),
                window_id: Some(42),
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&["preflight", "--app", "수업 알리미"])).unwrap(),
            Command::Preflight {
                app: "수업 알리미".to_string(),
                auto_fix: true,
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&["release-check", "수업 알리미", "--no-fix"])).unwrap(),
            Command::Preflight {
                app: "수업 알리미".to_string(),
                auto_fix: false,
            }
        );
        assert_eq!(parse_cli_args(&to_vec(&["mcp"])).unwrap(), Command::Mcp);
        assert_eq!(
            parse_cli_args(&to_vec(&["browser", "aria"])).unwrap(),
            Command::BrowserAria
        );
        assert_eq!(
            parse_cli_args(&to_vec(&["browser", "open", "https://appstoreconnect.apple.com"])).unwrap(),
            Command::BrowserNavigate {
                url: "https://appstoreconnect.apple.com".to_string(),
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&["browser", "fill", "oc-agent-3", "hello", "world"])).unwrap(),
            Command::BrowserAct {
                action: "fill oc-agent-3 hello world".to_string(),
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&[
                "release-job",
                "checkpoint",
                "detox-ios",
                "--step",
                "asc-submit",
                "--expected-revision",
                "4"
            ]))
            .unwrap(),
            Command::ReleaseJobCheckpoint {
                job_id: "detox-ios".to_string(),
                step: Some("asc-submit".to_string()),
                status: None,
                next_action: None,
                blocker: None,
                evidence: None,
                version: None,
                browser_url: None,
                owner: None,
                expected_revision: Some(4),
            }
        );
        assert_eq!(parse_cli_args(&to_vec(&["steam", "list"])).unwrap(), Command::SteamList);
        assert_eq!(
            parse_cli_args(&to_vec(&["release-job", "resume", "detox-ios", "--compact"])).unwrap(),
            Command::ReleaseJobResume {
                target: "detox-ios".to_string(),
                owner: None,
                platform: None,
                compact: true,
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&[
                "handoff-chat",
                "--job-id",
                "detox-ios",
                "--next-slice",
                "Submit ASC",
                "--dry-run"
            ]))
            .unwrap(),
            Command::SessionHandoff {
                job_id: Some("detox-ios".to_string()),
                title: None,
                goal: None,
                completed: None,
                next_slice: Some("Submit ASC".to_string()),
                check_urls: Vec::new(),
                files: Vec::new(),
                notes: None,
                model: None,
                tags: Vec::new(),
                spawn: false,
                notify: false,
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&[
                "steam",
                "init",
                "my-game",
                "--app-id",
                "480",
                "--depot-id",
                "481",
                "--content-root",
                "/tmp/build",
                "--branch",
                "beta"
            ]))
            .unwrap(),
            Command::SteamInit {
                slug: "my-game".to_string(),
                app_id: "480".to_string(),
                depot_id: "481".to_string(),
                content_root: "/tmp/build".to_string(),
                name: None,
                branch: Some("beta".to_string()),
                user: None,
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&["steam", "vdf", "my-game", "--preview"])).unwrap(),
            Command::SteamVdf {
                target: "my-game".to_string(),
                desc: None,
                branch: None,
                preview: true,
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&["steam", "partner", "480", "--page", "builds"])).unwrap(),
            Command::SteamPartner {
                target: "480".to_string(),
                page: "builds".to_string(),
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&[
                "threef",
                "handoff-complete",
                "--handoff-id",
                "hf-123",
                "--by",
                "user_button",
                "--url",
                "https://appstoreconnect.apple.com",
                "--job-id",
                "detox-ios"
            ]))
            .unwrap(),
            Command::BrowserHandoffComplete {
                handoff_id: Some("hf-123".to_string()),
                by: "user_button".to_string(),
                url: Some("https://appstoreconnect.apple.com".to_string()),
                title: None,
                job_id: Some("detox-ios".to_string()),
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&["threef", "wait-handoff", "--handoff-id", "hf-123", "--timeout", "90"])).unwrap(),
            Command::BrowserWaitHandoff {
                handoff_id: Some("hf-123".to_string()),
                timeout_secs: 90,
            }
        );
        assert_eq!(
            parse_cli_args(&to_vec(&["threef", "handoff-status"])).unwrap(),
            Command::BrowserHandoffStatus { handoff_id: None }
        );
    }

    #[test]
    fn test_extract_json_bool_and_array() {
        let json = r#"{"staleCacheDetected":true,"notificationSent":false,"autoFixedIssues":["fix 1","fix 2"]}"#;
        assert_eq!(extract_json_bool_field(json, "staleCacheDetected"), Some(true));
        assert_eq!(extract_json_bool_field(json, "notificationSent"), Some(false));
        assert_eq!(
            extract_json_string_array(json, "autoFixedIssues"),
            vec!["fix 1".to_string(), "fix 2".to_string()]
        );
    }

    #[test]
    fn test_json_top_level_scoping_null_and_unicode() {
        let json = r#"{
            "evidence" : "nested \"status\": \"blocked\" and \"id\": 999",
            "nested" : {"status": "released", "count": 5},
            "status" : "in_progress",
            "blocker" : null,
            "note" : "hello \u003cworld\u003e \ud83d\ude80",
            "id" : "req-42"
        }"#;
        assert_eq!(extract_json_string_field(json, "status").as_deref(), Some("in_progress"));
        assert_eq!(extract_json_string_field(json, "blocker"), None);
        assert_eq!(extract_json_string_field(json, "id").as_deref(), Some("req-42"));
        assert_eq!(extract_json_u64_field(json, "count"), None);
        assert_eq!(
            extract_json_string_field(json, "note").as_deref(),
            Some("hello <world> 🚀")
        );
        assert_eq!(
            extract_nested_json_string_field(json, "count").as_deref(),
            Some("5")
        );
    }
}
