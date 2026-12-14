use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::{
    decode_chunked, extract_json_bool_field, extract_json_string_array, extract_json_string_field,
    extract_json_u64_field, http_request, json_escape, parse_api_host_port, release_hub,
    restrict_dir_permissions, restrict_file_permissions, url_encode_segment, DEFAULT_API_URL,
};

#[derive(Debug, Clone)]
pub struct ThreeFEndpoint {
    pub host: String,
    pub port: u16,
    token: String,
    pub pid: Option<u64>,
}

pub fn default_control_file() -> PathBuf {
    if let Ok(custom) = std::env::var("THREEF_CONTROL_FILE") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if cfg!(target_os = "windows") {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let trimmed = appdata.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed)
                    .join("3F Browser")
                    .join("only-chat-control.json");
            }
        }
        return crate::user_home_dir()
            .join("AppData")
            .join("Roaming")
            .join("3F Browser")
            .join("only-chat-control.json");
    }
    macos_control_file_in(&crate::user_home_dir())
}

fn macos_control_file_in(home: &Path) -> PathBuf {
    let support = home.join("Library").join("Application Support").join("3F Browser");
    let primary = support.join("only-chat-control.json");
    match fs::symlink_metadata(&primary) {
        Ok(_) => primary,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            support.join("User Browser").join("only-chat-control.json")
        }
        Err(_) => primary,
    }
}

pub fn load_control_endpoint() -> Result<ThreeFEndpoint, String> {
    let path = default_control_file();
    let meta = fs::symlink_metadata(&path).map_err(|e| {
        format!(
            "3F Browser control file unavailable at {} ({e}). Is 3F Browser running?",
            path.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "Refusing unsafe 3F Browser control descriptor (not a regular file): {}",
            path.display()
        ));
    }
    if meta.len() > 4096 {
        return Err(format!(
            "Refusing oversized 3F Browser control descriptor ({} bytes): {}",
            meta.len(),
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        if (meta.permissions().mode() & 0o077) != 0 {
            return Err(format!(
                "Refusing insecure 3F Browser control descriptor permissions ({:o}): {}",
                meta.permissions().mode() & 0o777,
                path.display()
            ));
        }
        let _uid = meta.uid();
    }
    let raw = fs::read_to_string(&path).map_err(|e| {
        format!(
            "3F Browser control file unreadable at {} ({e}).",
            path.display()
        )
    })?;

    let host = extract_json_string_field(&raw, "host").unwrap_or_else(|| "127.0.0.1".to_string());
    if host != "127.0.0.1" && host != "localhost" {
        return Err(format!("Refusing non-loopback 3F Browser host '{host}'"));
    }
    let port_u64 = extract_json_u64_field(&raw, "port")
        .ok_or_else(|| "3F Browser control descriptor missing port".to_string())?;
    let port = u16::try_from(port_u64)
        .map_err(|_| format!("3F Browser control port out of range: {port_u64}"))?;
    if port == 0 {
        return Err("3F Browser control port must be > 0".to_string());
    }
    let token = extract_json_string_field(&raw, "token")
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| "3F Browser control descriptor missing auth token".to_string())?;
    let pid = extract_json_u64_field(&raw, "processIdentifier");

    Ok(ThreeFEndpoint {
        host,
        port,
        token,
        pid,
    })
}

fn parse_url_host_and_path(url: &str) -> Result<(String, String), String> {
    let trimmed = url.trim();
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("URL must not contain whitespace or control characters".to_string());
    }
    let after_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(|| "URL must start with http:// or https://".to_string())?;
    let (authority, path_part) = match after_scheme.find(['/', '?', '#']) {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, "/"),
    };
    if authority.is_empty() {
        return Err("URL must include a hostname".to_string());
    }
    if authority.contains('@') {
        return Err("URL must not contain embedded credentials".to_string());
    }
    let host = authority
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err("URL must include a valid hostname".to_string());
    }
    Ok((host, path_part.to_ascii_lowercase()))
}

fn host_matches(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

pub fn check_url_policy(url: &str) -> Result<(), String> {
    let (host, path_and_query) = parse_url_host_and_path(url)?;

    const BLOCKED_DOMAINS: &[&str] = &[
        "youtube.com",
        "youtu.be",
        "youtube-nocookie.com",
        "googlevideo.com",
        "comic.naver.com",
        "webtoons.com",
        "toptoon.com",
        "toomics.kr",
        "lezhin.com",
        "mrblue.com",
        "twitch.tv",
        "chzzk.naver.com",
        "afreecatv.com",
        "sooplive.co.kr",
        "pandalive.co.kr",
        "netflix.com",
        "tving.com",
        "wavve.com",
        "watcha.com",
    ];
    for domain in BLOCKED_DOMAINS {
        if host_matches(&host, domain) {
            return Err(format!(
                "Focus Fence 차단: '{domain}' 사이트는 집중 모드 및 내부 브라우저 정책에 의해 접근이 제한되어 있습니다."
            ));
        }
    }
    if host.contains("newtoki") || host.contains("manaboza") || host.contains("funbe") {
        return Err(
            "Focus Fence 차단: 웹툰/만화 사이트는 집중 모드 정책에 의해 접근이 제한되어 있습니다."
                .to_string(),
        );
    }
    if host == "series.naver.com" && path_and_query.starts_with("/comic") {
        return Err(
            "Focus Fence 차단: 네이버 시리즈 웹툰은 집중 모드 정책에 의해 접근이 제한되어 있습니다."
                .to_string(),
        );
    }
    if (host == "google.com" || host == "www.google.com" || host == "google.co.kr" || host == "www.google.co.kr")
        && (path_and_query == "/"
            || path_and_query.starts_with("/search")
            || path_and_query.starts_with("/webhp")
            || path_and_query.starts_with("/?q="))
    {
        return Err(
            "Focus Fence 차단: 일반 Google 검색 페이지는 집중 모드 정책에 의해 접근이 제한되어 있습니다."
                .to_string(),
        );
    }

    // Consult Only Chat Focus Fence policy endpoint when running (fail-open only if server unreachable)
    if std::env::var("THREEF_SKIP_SERVER_POLICY").ok().as_deref() != Some("1") {
        let raw_url = std::env::var("MOASIS_API_URL").unwrap_or_else(|_| DEFAULT_API_URL.to_string());
        if let Ok((api_host, api_port)) = parse_api_host_port(&raw_url) {
            let payload = format!("{{\"url\":{}}}", json_escape(url.trim()));
            if let Ok(res) = http_request(&api_host, api_port, "POST", "/api/browser/authorize", Some(&payload), 5) {
                if res.status == 403 || extract_json_bool_field(&res.body, "allowed") == Some(false) {
                    let rule = extract_json_string_field(&res.body, "rule")
                        .or_else(|| extract_json_string_field(&res.body, "reason"))
                        .unwrap_or_else(|| "blocked_by_focus_fence".to_string());
                    return Err(format!("Focus Fence 차단: {rule}"));
                }
            }
        }
    }

    Ok(())
}

pub fn request_threef(
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout_secs: u64,
) -> Result<(u16, String), String> {
    let ep = load_control_endpoint()?;
    let addr = format!("{}:{}", ep.host, ep.port);
    let mut stream = TcpStream::connect(&addr)
        .map_err(|e| format!("Failed to connect to 3F Browser at {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(timeout_secs)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let host_header = format!("127.0.0.1:{}", ep.port);
    let payload = body.unwrap_or("");
    // 3F Browser control server rejects requests containing an Origin header.
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Authorization: Bearer {}\r\n\
         Accept: application/json\r\n\
         Connection: close\r\n",
        ep.token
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
        .map_err(|e| format!("3F Browser HTTP write failed: {e}"))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("3F Browser HTTP read failed: {e}"))?;

    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "Malformed HTTP response from 3F Browser".to_string())?;
    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("Malformed 3F Browser HTTP status line: {status_line}"))?;

    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    let raw_body = &raw[header_end + 4..];
    let body_bytes = if is_chunked {
        decode_chunked(raw_body)?
    } else {
        raw_body.to_vec()
    };

    Ok((status, String::from_utf8_lossy(&body_bytes).to_string()))
}

fn call_checked(method: &str, path: &str, body: Option<&str>, timeout_secs: u64) -> Result<String, String> {
    let (status, resp_body) = request_threef(method, path, body, timeout_secs)?;
    if status != 200 {
        return Err(format!("3F Browser {method} {path} returned HTTP {status}: {resp_body}"));
    }
    Ok(resp_body)
}

fn append_session_query(path: &str, session: Option<&str>) -> String {
    match session.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(s) => format!("{path}?session={}", url_encode_segment(s)),
        None => path.to_string(),
    }
}

pub fn status() -> Result<String, String> {
    status_with_session(None)
}

pub fn status_with_session(session: Option<&str>) -> Result<String, String> {
    let ep = load_control_endpoint()?;
    let path = append_session_query("/v1/status", session);
    let (status_code, resp_body) = request_threef("GET", &path, None, 10)?;
    if status_code == 503 && resp_body.contains("browser view not ready") {
        let pid_str = ep
            .pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "null".to_string());
        return Ok(format!(
            "{{\"enabled\":true,\"available\":true,\"isOpen\":false,\"ready\":false,\"controlAvailable\":true,\"port\":{},\"processIdentifier\":{pid_str},\"error\":\"browser view not ready\"}}",
            ep.port
        ));
    }
    if status_code != 200 {
        return Err(format!("3F Browser GET /v1/status returned HTTP {status_code}: {resp_body}"));
    }
    Ok(resp_body)
}

pub fn policy_status() -> Result<String, String> {
    call_checked("GET", "/v1/policy/status", None, 10)
}

fn check_current_page_allowed(session: Option<&str>) -> Result<(), String> {
    let st = status_with_session(session)?;
    if extract_json_bool_field(&st, "isOpen") == Some(false) {
        return Err("3F Browser에 열린 페이지가 없습니다 (browser view not ready). 먼저 threef_navigate로 URL을 여세요.".to_string());
    }
    if let Some(url) = extract_json_string_field(&st, "url") {
        if !url.trim().is_empty() && url != "about:blank" {
            check_url_policy(&url)?;
        }
    }
    Ok(())
}

pub fn aria() -> Result<String, String> {
    aria_with_session(None)
}

pub fn aria_with_session(session: Option<&str>) -> Result<String, String> {
    check_current_page_allowed(session)?;
    let path = append_session_query("/v1/aria", session);
    call_checked("GET", &path, None, 15)
}

pub fn read_page() -> Result<String, String> {
    read_page_with_session(None)
}

pub fn read_page_with_session(session: Option<&str>) -> Result<String, String> {
    check_current_page_allowed(session)?;
    let path = append_session_query("/v1/read", session);
    call_checked("GET", &path, None, 15)
}

#[cfg(target_os = "macos")]
fn resolve_vdm_bin() -> Option<PathBuf> {
    if std::env::var("THREEF_DISABLE_VDM").ok().as_deref() == Some("1")
        || std::env::var("THREEF_DISABLE_SPACEO").ok().as_deref() == Some("1")
    {
        return None;
    }
    for env_key in ["VDM_BIN", "SPACEO_BIN"] {
        if let Ok(custom) = std::env::var(env_key) {
            let p = PathBuf::from(custom.trim());
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for bin_name in ["vdm", "spaceo"] {
        let candidate = crate::user_home_dir().join(".local").join("bin").join(bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn run_vdm_json(args: &[&str]) -> Result<String, String> {
    let bin = resolve_vdm_bin().ok_or_else(|| "vdm binary not found".to_string())?;
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run vdm: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        return Err(if !stdout.is_empty() { stdout } else { stderr });
    }
    Ok(stdout)
}

#[cfg(target_os = "macos")]
fn ensure_vdm_threef_background(pid_hint: Option<u64>) -> Result<String, String> {
    if std::env::var("THREEF_DISABLE_VDM").ok().as_deref() == Some("1")
        || std::env::var("THREEF_DISABLE_SPACEO").ok().as_deref() == Some("1")
    {
        return Ok("vdm_disabled".to_string());
    }
    if resolve_vdm_bin().is_none() {
        return Ok("vdm_unavailable".to_string());
    }
    let list_json = match run_vdm_json(&["session", "list", "--operator", "--json"]) {
        Ok(s) => s,
        Err(e) => return Ok(format!("vdm_unavailable:{e}")),
    };
    let has_handoff = list_json.contains("\"id\":\"3f-browser\"")
        && list_json.contains("\"humanHandoffActive\":true");
    if has_handoff {
        return Ok("handoff_active".to_string());
    }

    let pid = match pid_hint.or_else(|| load_control_endpoint().ok().and_then(|e| e.pid)) {
        Some(p) if p > 0 => p,
        _ => return Ok("pid_unknown".to_string()),
    };

    let pid_needle = format!("\"pid\":{pid}");
    if list_json.contains(&pid_needle) {
        return Ok("already_in_vdm".to_string());
    }

    let lease = if list_json.contains("\"id\":\"3f-browser\"") {
        let claimed = run_vdm_json(&[
            "session",
            "claim",
            "--session",
            "3f-browser",
            "--controller-id",
            "moasis-threef",
            "--controller-label",
            "Moasis 3F Browser",
            "--controller-kind",
            "other",
            "--controller-ttl",
            "3600",
            "--orphan-grace",
            "1800",
            "--json",
        ])?;
        extract_json_string_field(&claimed, "controllerLeaseID")
            .ok_or_else(|| "vdm claim did not return controllerLeaseID".to_string())?
    } else {
        let created = run_vdm_json(&[
            "session",
            "create",
            "--name",
            "3f-browser",
            "--title",
            "3F Browser (AI Background)",
            "--controller-id",
            "moasis-threef",
            "--controller-label",
            "Moasis 3F Browser",
            "--controller-kind",
            "other",
            "--controller-ttl",
            "3600",
            "--orphan-grace",
            "1800",
            "--json",
        ])?;
        extract_json_string_field(&created, "controllerLeaseID")
            .ok_or_else(|| "vdm session create did not return controllerLeaseID".to_string())?
    };

    let pid_str = pid.to_string();
    let _ = run_vdm_json(&[
        "adopt",
        "--session",
        "3f-browser",
        "--lease",
        &lease,
        "--pid",
        &pid_str,
        "--json",
    ])?;
    Ok("adopted_to_vdm".to_string())
}

#[cfg(not(target_os = "macos"))]
fn ensure_vdm_threef_background(_pid_hint: Option<u64>) -> Result<String, String> {
    Ok("unsupported_os".to_string())
}

// @moasis-feature:threef-session-navigation
fn open_via_threef_deeplink(url: &str, body_for_navigation: &str, named_session: bool) -> Result<String, String> {
    if named_session {
        return Err("3F_SESSION_NOT_READY: start the 3F agent control instance and retry the same named session. The destination was not opened outside that session.".to_string());
    }
    if std::env::var("THREEF_DISABLE_EXTERNAL_OPEN").ok().as_deref() == Some("1") {
        return Err("3F Browser deep-link wake-up disabled".to_string());
    }
    let deep_link = format!("threef://open?url={}", url_encode_segment(url));
    let bundle_id = std::env::var("THREEF_BUNDLE_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "com.rogan.threef.browser".to_string());
    let out = if cfg!(target_os = "macos") {
        let with_bg = Command::new("/usr/bin/open")
            .args(["-g", "-b", &bundle_id, &deep_link, "--args", "--vdm-background"])
            .output()
            .map_err(|e| format!("Failed to launch 3F Browser via open: {e}"))?;
        if with_bg.status.success() {
            with_bg
        } else {
            Command::new("/usr/bin/open")
                .args(["-g", "-b", &bundle_id, &deep_link])
                .output()
                .map_err(|e| format!("Failed to launch 3F Browser via open: {e}"))?
        }
    } else if cfg!(target_os = "windows") {
        Command::new("cmd")
            .args(["/C", "start", "", &deep_link])
            .output()
            .map_err(|e| format!("Failed to launch 3F Browser via start: {e}"))?
    } else {
        return Err("3F Browser deep-link wake-up unsupported on this OS".to_string());
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("open 3F Browser failed: {stderr}"));
    }
    for _ in 0..75 {
        thread::sleep(Duration::from_millis(200));
        if let Ok((200, body)) = request_threef("GET", "/v1/status", None, 5) {
            let pid = extract_json_u64_field(&body, "processIdentifier");
            let _ = ensure_vdm_threef_background(pid);
            return call_checked("POST", "/v1/navigate", Some(body_for_navigation), 25);
        }
    }
    Err("3F Browser launched via threef://open, but browser view did not become ready within 15s".to_string())
}

pub fn navigate(url: &str) -> Result<String, String> {
    navigate_with_session(url, None)
}

pub fn navigate_with_session(url: &str, session: Option<&str>) -> Result<String, String> {
    let trimmed = url.trim();
    check_url_policy(trimmed)?;
    let handoff_active = ensure_vdm_threef_background(None)
        .map(|s| s == "handoff_active")
        .unwrap_or(false);
    let bg_flag = if handoff_active { "false" } else { "true" };
    let session_part = session
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| format!(",\"session\":{}", json_escape(s)))
        .unwrap_or_default();
    let body = format!("{{\"url\":{},\"background\":{bg_flag}{session_part}}}", json_escape(trimmed));
    let res = match request_threef("POST", "/v1/navigate", Some(&body), 25) {
        Ok((200, resp_body)) => Ok(resp_body),
        Ok((503, resp_body)) if resp_body.contains("browser view not ready") => {
            open_via_threef_deeplink(trimmed, &body, !session_part.is_empty())
        }
        Ok((status_code, resp_body)) => {
            Err(format!("3F Browser POST /v1/navigate returned HTTP {status_code}: {resp_body}"))
        }
        Err(err) => open_via_threef_deeplink(trimmed, &body, !session_part.is_empty())
            .map_err(|wake_err| format!("{err}; {wake_err}")),
    }?;
    if !handoff_active {
        let _ = ensure_vdm_threef_background(None);
    }
    Ok(res)
}

pub fn handoff_to_user(reason: &str) -> Result<String, String> {
    let trimmed = reason.trim();
    let why = if trimmed.is_empty() { "사용자 로그인/인증 필요" } else { trimmed };
    let _ = ensure_vdm_threef_background(None);
    let payload = format!("{{\"reason\":{}}}", json_escape(why));
    let _ = request_threef("POST", "/v1/window/handoff", Some(&payload), 10);
    #[cfg(target_os = "macos")]
    {
        if resolve_vdm_bin().is_some() {
            let out = run_vdm_json(&[
                "session",
                "pause",
                "--session",
                "3f-browser",
                "--operator",
                "--bring-to-front",
                "--reason",
                why,
                "--json",
            ]);
            if let Ok(vdm_resp) = out {
                return Ok(format!(
                    "{{\"ok\":true,\"mode\":\"foreground_handoff\",\"reason\":{},\"vdm\":{vdm_resp}}}",
                    json_escape(why)
                ));
            }
        }
    }
    let handoff_url = format!("threef://handoff?reason={}", url_encode_segment(why));
    let open_md = format!("[지금 창 열기]({handoff_url})");
    Ok(format!(
        "{{\"ok\":true,\"mode\":\"foreground_handoff\",\"reason\":{},\"open_window_url\":{},\"open_window_markdown\":{}}}",
        json_escape(why),
        json_escape(&handoff_url),
        json_escape(&open_md)
    ))
}

#[derive(Debug, Clone, Default)]
pub struct HandoffOptions {
    pub reason: String,
    pub url: Option<String>,
    pub session: Option<String>,
    pub job_id: Option<String>,
    pub resume_prompt: Option<String>,
    pub success_url_contains: Vec<String>,
    pub auto_detect_login: bool,
    pub wait: bool,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct ThreeFHandoffRecord {
    pub handoff_id: String,
    pub status: String,
    pub reason: String,
    pub url: String,
    pub session: String,
    pub job_id: String,
    pub resume_prompt: String,
    pub success_url_contains: Vec<String>,
    pub auto_detect_login: bool,
    pub auto_resume: bool,
    pub waiter_active: bool,
    pub waiter_pid: u64,
    pub created_at: u64,
    pub updated_at: u64,
    pub completed_at: u64,
    pub completed_by: String,
    pub completed_url: String,
    pub completed_title: String,
    pub resumed_at: u64,
    pub resumed_conversation_id: String,
}

static NEXT_HANDOFF_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn handoffs_dir(rdir: &Path) -> PathBuf {
    rdir.parent().unwrap_or(rdir).join("handoffs")
}

fn new_handoff_id() -> String {
    let seq = NEXT_HANDOFF_SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "hf-{}-{}-{}",
        release_hub::now_unix_secs(),
        std::process::id(),
        seq
    )
}

fn handoff_record_path(rdir: &Path, handoff_id: &str) -> Result<PathBuf, String> {
    let safe = release_hub::sanitize_id(handoff_id)?;
    Ok(handoffs_dir(rdir).join(format!("{safe}.json")))
}

fn string_vec_to_json(items: &[String]) -> String {
    let mut out = String::from("[");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&json_escape(item));
    }
    out.push(']');
    out
}

pub fn handoff_record_to_json(rec: &ThreeFHandoffRecord) -> String {
    format!(
        "{{\"handoff_id\":{},\"status\":{},\"reason\":{},\"url\":{},\"session\":{},\"job_id\":{},\"resume_prompt\":{},\"success_url_contains\":{},\"auto_detect_login\":{},\"auto_resume\":{},\"waiter_active\":{},\"waiter_pid\":{},\"created_at\":{},\"updated_at\":{},\"completed_at\":{},\"completed_by\":{},\"completed_url\":{},\"completed_title\":{},\"resumed_at\":{},\"resumed_conversation_id\":{}}}",
        json_escape(&rec.handoff_id),
        json_escape(&rec.status),
        json_escape(&rec.reason),
        json_escape(&rec.url),
        json_escape(&rec.session),
        json_escape(&rec.job_id),
        json_escape(&rec.resume_prompt),
        string_vec_to_json(&rec.success_url_contains),
        if rec.auto_detect_login { "true" } else { "false" },
        if rec.auto_resume { "true" } else { "false" },
        if rec.waiter_active { "true" } else { "false" },
        rec.waiter_pid,
        rec.created_at,
        rec.updated_at,
        rec.completed_at,
        json_escape(&rec.completed_by),
        json_escape(&rec.completed_url),
        json_escape(&rec.completed_title),
        rec.resumed_at,
        json_escape(&rec.resumed_conversation_id),
    )
}

fn parse_handoff_record(raw: &str) -> Result<ThreeFHandoffRecord, String> {
    let handoff_id = extract_json_string_field(raw, "handoff_id")
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "ThreeFHandoffRecord missing handoff_id".to_string())?;
    Ok(ThreeFHandoffRecord {
        handoff_id,
        status: extract_json_string_field(raw, "status").unwrap_or_else(|| "waiting_user".to_string()),
        reason: extract_json_string_field(raw, "reason").unwrap_or_default(),
        url: extract_json_string_field(raw, "url").unwrap_or_default(),
        session: extract_json_string_field(raw, "session").unwrap_or_default(),
        job_id: extract_json_string_field(raw, "job_id").unwrap_or_default(),
        resume_prompt: extract_json_string_field(raw, "resume_prompt").unwrap_or_default(),
        success_url_contains: extract_json_string_array(raw, "success_url_contains"),
        auto_detect_login: extract_json_bool_field(raw, "auto_detect_login").unwrap_or(true),
        auto_resume: extract_json_bool_field(raw, "auto_resume").unwrap_or(true),
        waiter_active: extract_json_bool_field(raw, "waiter_active").unwrap_or(false),
        waiter_pid: extract_json_u64_field(raw, "waiter_pid").unwrap_or(0),
        created_at: extract_json_u64_field(raw, "created_at").unwrap_or(0),
        updated_at: extract_json_u64_field(raw, "updated_at").unwrap_or(0),
        completed_at: extract_json_u64_field(raw, "completed_at").unwrap_or(0),
        completed_by: extract_json_string_field(raw, "completed_by").unwrap_or_default(),
        completed_url: extract_json_string_field(raw, "completed_url").unwrap_or_default(),
        completed_title: extract_json_string_field(raw, "completed_title").unwrap_or_default(),
        resumed_at: extract_json_u64_field(raw, "resumed_at").unwrap_or(0),
        resumed_conversation_id: extract_json_string_field(raw, "resumed_conversation_id")
            .unwrap_or_default(),
    })
}

pub fn save_handoff_record(rdir: &Path, rec: &ThreeFHandoffRecord) -> Result<(), String> {
    let dir = handoffs_dir(rdir);
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create handoffs dir {}: {e}", dir.display()))?;
    restrict_dir_permissions(&dir);
    let target = handoff_record_path(rdir, &rec.handoff_id)?;
    let tmp = dir.join(format!(
        ".{}.{}.{}.tmp",
        rec.handoff_id,
        std::process::id(),
        NEXT_HANDOFF_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let json = handoff_record_to_json(rec);
    fs::write(&tmp, json.as_bytes())
        .map_err(|e| format!("Failed to write handoff temp {}: {e}", tmp.display()))?;
    restrict_file_permissions(&tmp)?;
    fs::rename(&tmp, &target)
        .map_err(|e| format!("Failed to persist handoff {}: {e}", target.display()))?;
    Ok(())
}

pub fn load_handoff_record(rdir: &Path, handoff_id: &str) -> Result<Option<ThreeFHandoffRecord>, String> {
    let path = handoff_record_path(rdir, handoff_id)?;
    match fs::read_to_string(&path) {
        Ok(raw) => Ok(Some(parse_handoff_record(&raw)?)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("Failed to read handoff {}: {err}", path.display())),
    }
}

pub fn list_handoff_records(rdir: &Path, status_filter: Option<&str>) -> Result<Vec<ThreeFHandoffRecord>, String> {
    let dir = handoffs_dir(rdir);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut records = Vec::new();
    let entries = fs::read_dir(&dir)
        .map_err(|e| format!("Failed to read handoffs dir {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(rec) = parse_handoff_record(&raw) {
                if let Some(filter) = status_filter {
                    if rec.status != filter {
                        continue;
                    }
                }
                records.push(rec);
            }
        }
    }
    records.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| b.handoff_id.cmp(&a.handoff_id))
    });
    Ok(records)
}

pub fn handoff_status_json(rdir: &Path, handoff_id: Option<&str>) -> Result<String, String> {
    let record = match handoff_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => load_handoff_record(rdir, id)?,
        None => list_handoff_records(rdir, Some("waiting_user"))?
            .into_iter()
            .next()
            .or_else(|| list_handoff_records(rdir, None).ok().and_then(|v| v.into_iter().next())),
    };
    let browser_status = status().ok().unwrap_or_else(|| "null".to_string());
    match record {
        Some(rec) => Ok(format!(
            "{{\"ok\":true,\"has_handoff\":true,\"handoff\":{},\"browser\":{browser_status}}}",
            handoff_record_to_json(&rec)
        )),
        None => Ok(format!(
            "{{\"ok\":true,\"has_handoff\":false,\"handoff\":null,\"browser\":{browser_status}}}"
        )),
    }
}

pub fn arm_release_job_handoff(
    rdir: &Path,
    job: &release_hub::ReleaseJob,
) -> Result<ThreeFHandoffRecord, String> {
    if let Some(existing) = list_handoff_records(rdir, Some("waiting_user"))?
        .into_iter()
        .find(|r| r.job_id == job.job_id)
    {
        return Ok(existing);
    }
    let now = release_hub::now_unix_secs();
    let rec = ThreeFHandoffRecord {
        handoff_id: new_handoff_id(),
        status: "waiting_user".to_string(),
        reason: if job.blocker.trim().is_empty() {
            job.next_action.clone()
        } else {
            job.blocker.clone()
        },
        url: job.browser_url.clone(),
        session: job.job_id.clone(),
        job_id: job.job_id.clone(),
        resume_prompt: String::new(),
        success_url_contains: Vec::new(),
        auto_detect_login: true,
        auto_resume: true,
        waiter_active: false,
        waiter_pid: 0,
        created_at: now,
        updated_at: now,
        completed_at: 0,
        completed_by: String::new(),
        completed_url: String::new(),
        completed_title: String::new(),
        resumed_at: 0,
        resumed_conversation_id: String::new(),
    };
    save_handoff_record(rdir, &rec)?;
    Ok(rec)
}

fn build_handoff_deeplink(reason: &str, url: &str, job_id: &str, handoff_id: &str) -> String {
    let mut link = format!(
        "threef://handoff?reason={}&handoff_id={}",
        url_encode_segment(reason),
        url_encode_segment(handoff_id)
    );
    if !url.trim().is_empty() {
        link.push_str("&url=");
        link.push_str(&url_encode_segment(url.trim()));
    }
    if !job_id.trim().is_empty() {
        link.push_str("&job_id=");
        link.push_str(&url_encode_segment(job_id.trim()));
    }
    link
}

fn send_handoff_to_browser(rec: &ThreeFHandoffRecord) -> Result<String, String> {
    let _ = ensure_vdm_threef_background(None);
    let payload = format!(
        "{{\"reason\":{},\"handoffId\":{},\"url\":{},\"jobId\":{},\"session\":{},\"successUrlContains\":{},\"autoDetectLogin\":{},\"waiterPid\":{}}}",
        json_escape(&rec.reason),
        json_escape(&rec.handoff_id),
        json_escape(&rec.url),
        json_escape(&rec.job_id),
        json_escape(&rec.session),
        string_vec_to_json(&rec.success_url_contains),
        if rec.auto_detect_login { "true" } else { "false" },
        rec.waiter_pid
    );
    let browser_resp = request_threef("POST", "/v1/window/handoff", Some(&payload), 10)
        .map(|(_, b)| b)
        .unwrap_or_else(|_| "{}".to_string());
    #[cfg(target_os = "macos")]
    {
        if resolve_vdm_bin().is_some() {
            let _ = run_vdm_json(&[
                "session",
                "pause",
                "--session",
                "3f-browser",
                "--operator",
                "--bring-to-front",
                "--reason",
                &rec.reason,
                "--json",
            ]);
        }
    }
    Ok(browser_resp)
}

pub fn handoff_and_wait(rdir: &Path, opts: HandoffOptions) -> Result<String, String> {
    let why = {
        let trimmed = opts.reason.trim();
        if trimmed.is_empty() {
            "사용자 로그인/인증 필요".to_string()
        } else {
            trimmed.to_string()
        }
    };
    let target_url = opts.url.as_deref().map(str::trim).unwrap_or("").to_string();
    let session_name = opts.session.as_deref().map(str::trim).unwrap_or("").to_string();
    let job_id = opts.job_id.as_deref().map(str::trim).unwrap_or("").to_string();

    if !target_url.is_empty() {
        check_url_policy(&target_url)?;
        let _ = navigate_with_session(
            &target_url,
            if session_name.is_empty() { None } else { Some(session_name.as_str()) },
        );
    }

    let now = release_hub::now_unix_secs();
    let rec = ThreeFHandoffRecord {
        handoff_id: new_handoff_id(),
        status: "waiting_user".to_string(),
        reason: why.clone(),
        url: target_url.clone(),
        session: session_name.clone(),
        job_id: job_id.clone(),
        resume_prompt: opts.resume_prompt.unwrap_or_default().trim().to_string(),
        success_url_contains: opts
            .success_url_contains
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        auto_detect_login: opts.auto_detect_login,
        auto_resume: true,
        waiter_active: opts.wait,
        waiter_pid: if opts.wait { std::process::id() as u64 } else { 0 },
        created_at: now,
        updated_at: now,
        completed_at: 0,
        completed_by: String::new(),
        completed_url: String::new(),
        completed_title: String::new(),
        resumed_at: 0,
        resumed_conversation_id: String::new(),
    };
    save_handoff_record(rdir, &rec)?;
    let _ = send_handoff_to_browser(&rec)?;

    if !cfg!(test) {
        release_hub::send_macos_notification(
            "3F Browser 로그인/인증 대기 중",
            &format!("{why} — 완료 후 '로그인 완료 · AI 작업 재개'를 누르세요."),
        );
    }

    if !opts.wait {
        let handoff_url = build_handoff_deeplink(&rec.reason, &rec.url, &rec.job_id, &rec.handoff_id);
        let open_md = format!("[지금 창 열기]({handoff_url})");
        return Ok(format!(
            "{{\"ok\":true,\"mode\":\"foreground_handoff\",\"status\":\"waiting_user\",\"handoff_id\":{},\"reason\":{},\"auto_resume_armed\":true,\"open_window_url\":{},\"open_window_markdown\":{},\"handoff\":{}}}",
            json_escape(&rec.handoff_id),
            json_escape(&rec.reason),
            json_escape(&handoff_url),
            json_escape(&open_md),
            handoff_record_to_json(&rec),
        ));
    }

    let timeout = if opts.timeout_secs == 0 {
        55
    } else {
        opts.timeout_secs.clamp(1, 600)
    };
    wait_for_handoff(rdir, Some(&rec.handoff_id), timeout)
}

fn finalize_completed_handoff(
    rdir: &Path,
    rec: &mut ThreeFHandoffRecord,
) -> Result<String, String> {
    let session_opt = if rec.session.trim().is_empty() {
        None
    } else {
        Some(rec.session.as_str())
    };
    let _ = resume_background(Some("handoff_completed"));
    let live_status = status_with_session(session_opt).ok();
    let live_url = live_status
        .as_deref()
        .and_then(|s| extract_json_string_field(s, "url"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| rec.completed_url.clone());
    let live_title = live_status
        .as_deref()
        .and_then(|s| extract_json_string_field(s, "title"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| rec.completed_title.clone());
    let ready = live_status
        .as_deref()
        .and_then(|s| extract_json_bool_field(s, "ready"))
        .unwrap_or(true);

    let now = release_hub::now_unix_secs();
    if rec.completed_at == 0 {
        rec.completed_at = now;
    }
    if rec.completed_by.is_empty() {
        rec.completed_by = "browser_signal".to_string();
    }
    if rec.completed_url.is_empty() {
        rec.completed_url = live_url.clone();
    }
    if rec.completed_title.is_empty() {
        rec.completed_title = live_title.clone();
    }
    rec.status = "resumed".to_string();
    rec.resumed_at = now;
    rec.waiter_active = false;
    rec.updated_at = now;
    save_handoff_record(rdir, rec)?;

    let mut resumed_job_json = "null".to_string();
    if !rec.job_id.trim().is_empty() {
        let ev = format!(
            "3F login completed ({}) at {}",
            rec.completed_by,
            if live_url.is_empty() { &rec.url } else { &live_url }
        );
        if let Ok(updated_job) = release_hub::mark_job_resumed_after_login(rdir, &rec.job_id, &ev) {
            resumed_job_json = release_hub::job_to_json(&updated_job);
        }
    }

    Ok(format!(
        "{{\"ok\":true,\"status\":\"completed\",\"resumed\":true,\"handoff_id\":{},\"completed_by\":{},\"url\":{},\"title\":{},\"ready\":{},\"job_id\":{},\"job\":{},\"handoff\":{}}}",
        json_escape(&rec.handoff_id),
        json_escape(&rec.completed_by),
        json_escape(&live_url),
        json_escape(&live_title),
        if ready { "true" } else { "false" },
        json_escape(&rec.job_id),
        resumed_job_json,
        handoff_record_to_json(rec),
    ))
}

#[cfg(target_os = "macos")]
fn is_vdm_handoff_still_paused() -> Option<bool> {
    if resolve_vdm_bin().is_none() {
        return None;
    }
    let list_json = run_vdm_json(&["session", "list", "--operator", "--json"]).ok()?;
    if !list_json.contains("\"id\":\"3f-browser\"") {
        return None;
    }
    let paused = list_json.contains("\"humanHandoffActive\":true")
        || list_json.contains("\"inputPaused\":true");
    Some(paused)
}

#[cfg(not(target_os = "macos"))]
fn is_vdm_handoff_still_paused() -> Option<bool> {
    None
}

pub fn wait_for_handoff(
    rdir: &Path,
    handoff_id: Option<&str>,
    timeout_secs: u64,
) -> Result<String, String> {
    let mut rec = match handoff_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => load_handoff_record(rdir, id)?
            .ok_or_else(|| format!("Handoff '{id}' not found"))?,
        None => {
            if let Some(waiting) = list_handoff_records(rdir, Some("waiting_user"))?
                .into_iter()
                .next()
            {
                waiting
            } else if let Some(completed) = list_handoff_records(rdir, Some("completed"))?
                .into_iter()
                .next()
            {
                completed
            } else if let Ok(st) = status() {
                let browser_handoff_status = extract_json_string_field(&st, "handoffStatus")
                    .unwrap_or_default();
                let browser_handoff_active = extract_json_bool_field(&st, "handoffActive")
                    .unwrap_or(false);
                if browser_handoff_active || browser_handoff_status == "completed" {
                    let now = release_hub::now_unix_secs();
                    let synthetic = ThreeFHandoffRecord {
                        handoff_id: extract_json_string_field(&st, "handoffId")
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(new_handoff_id),
                        status: if browser_handoff_status == "completed" {
                            "completed".to_string()
                        } else {
                            "waiting_user".to_string()
                        },
                        reason: extract_json_string_field(&st, "handoffReason")
                            .unwrap_or_else(|| "사용자 로그인/인증 대기".to_string()),
                        url: extract_json_string_field(&st, "url").unwrap_or_default(),
                        session: String::new(),
                        job_id: extract_json_string_field(&st, "handoffJobId").unwrap_or_default(),
                        resume_prompt: String::new(),
                        success_url_contains: Vec::new(),
                        auto_detect_login: true,
                        auto_resume: true,
                        waiter_active: false,
                        waiter_pid: 0,
                        created_at: now,
                        updated_at: now,
                        completed_at: 0,
                        completed_by: extract_json_string_field(&st, "handoffCompletedBy")
                            .unwrap_or_default(),
                        completed_url: extract_json_string_field(&st, "handoffCompletedURL")
                            .unwrap_or_default(),
                        completed_title: extract_json_string_field(&st, "handoffCompletedTitle")
                            .unwrap_or_default(),
                        resumed_at: 0,
                        resumed_conversation_id: String::new(),
                    };
                    save_handoff_record(rdir, &synthetic)?;
                    synthetic
                } else {
                    return Ok("{\"ok\":false,\"status\":\"no_active_handoff\",\"message\":\"현재 대기 중인 3F 브라우저 로그인 핸드오프가 없습니다.\"}".to_string());
                }
            } else {
                return Ok("{\"ok\":false,\"status\":\"no_active_handoff\",\"message\":\"현재 대기 중인 3F 브라우저 로그인 핸드오프가 없습니다.\"}".to_string());
            }
        }
    };

    if rec.status == "completed" {
        return finalize_completed_handoff(rdir, &mut rec);
    }
    if rec.status == "resumed" {
        return Ok(format!(
            "{{\"ok\":true,\"status\":\"completed\",\"resumed\":true,\"handoff_id\":{},\"completed_by\":{},\"url\":{},\"handoff\":{}}}",
            json_escape(&rec.handoff_id),
            json_escape(&rec.completed_by),
            json_escape(&rec.completed_url),
            handoff_record_to_json(&rec),
        ));
    }
    if rec.status == "cancelled" {
        return Ok(format!(
            "{{\"ok\":false,\"status\":\"cancelled\",\"handoff_id\":{},\"handoff\":{}}}",
            json_escape(&rec.handoff_id),
            handoff_record_to_json(&rec),
        ));
    }

    rec.waiter_active = true;
    rec.waiter_pid = std::process::id() as u64;
    rec.updated_at = release_hub::now_unix_secs();
    save_handoff_record(rdir, &rec)?;

    struct WaiterGuard<'a> {
        rdir: &'a Path,
        handoff_id: String,
    }
    impl Drop for WaiterGuard<'_> {
        fn drop(&mut self) {
            if let Ok(Some(mut current)) = load_handoff_record(self.rdir, &self.handoff_id) {
                if current.waiter_active {
                    current.waiter_active = false;
                    current.updated_at = release_hub::now_unix_secs();
                    let _ = save_handoff_record(self.rdir, &current);
                }
            }
        }
    }
    let _guard = WaiterGuard {
        rdir,
        handoff_id: rec.handoff_id.clone(),
    };

    let clamped_timeout = timeout_secs.clamp(1, 600);
    let deadline = Instant::now() + Duration::from_secs(clamped_timeout);
    let start = Instant::now();
    let poll_ms: u64 = if cfg!(test) || std::env::var("MOASIS_TEST_FAST_POLL").ok().as_deref() == Some("1") {
        50
    } else {
        400
    };
    let mut saw_browser_handoff_active = false;
    let mut vdm_was_paused = is_vdm_handoff_still_paused().unwrap_or(false);
    let mut iter = 0u64;

    loop {
        if let Ok(Some(mut disk_rec)) = load_handoff_record(rdir, &rec.handoff_id) {
            if disk_rec.status == "completed" {
                return finalize_completed_handoff(rdir, &mut disk_rec);
            }
            if disk_rec.status == "resumed" {
                return Ok(format!(
                    "{{\"ok\":true,\"status\":\"completed\",\"resumed\":true,\"handoff_id\":{},\"completed_by\":{},\"url\":{},\"handoff\":{}}}",
                    json_escape(&disk_rec.handoff_id),
                    json_escape(&disk_rec.completed_by),
                    json_escape(&disk_rec.completed_url),
                    handoff_record_to_json(&disk_rec),
                ));
            }
            if disk_rec.status == "cancelled" {
                return Ok(format!(
                    "{{\"ok\":false,\"status\":\"cancelled\",\"handoff_id\":{},\"handoff\":{}}}",
                    json_escape(&disk_rec.handoff_id),
                    handoff_record_to_json(&disk_rec),
                ));
            }
        }

        let session_opt = if rec.session.trim().is_empty() {
            None
        } else {
            Some(rec.session.as_str())
        };
        if let Ok(st) = status_with_session(session_opt) {
            let browser_handoff_active = extract_json_bool_field(&st, "handoffActive").unwrap_or(false);
            let browser_handoff_status = extract_json_string_field(&st, "handoffStatus").unwrap_or_default();
            let browser_handoff_id = extract_json_string_field(&st, "handoffId").unwrap_or_default();
            let bg_mode = extract_json_bool_field(&st, "backgroundOnlyMode").unwrap_or(false);

            if browser_handoff_active {
                saw_browser_handoff_active = true;
            }
            let same_handoff = browser_handoff_id.is_empty() || browser_handoff_id == rec.handoff_id;
            if same_handoff && browser_handoff_status == "completed" {
                rec.status = "completed".to_string();
                rec.completed_at = release_hub::now_unix_secs();
                rec.completed_by = extract_json_string_field(&st, "handoffCompletedBy")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "browser_status".to_string());
                rec.completed_url = extract_json_string_field(&st, "handoffCompletedURL")
                    .or_else(|| extract_json_string_field(&st, "url"))
                    .unwrap_or_default();
                rec.completed_title = extract_json_string_field(&st, "handoffCompletedTitle")
                    .or_else(|| extract_json_string_field(&st, "title"))
                    .unwrap_or_default();
                return finalize_completed_handoff(rdir, &mut rec);
            }
            if saw_browser_handoff_active && !browser_handoff_active && bg_mode {
                rec.status = "completed".to_string();
                rec.completed_at = release_hub::now_unix_secs();
                rec.completed_by = "browser_background".to_string();
                rec.completed_url = extract_json_string_field(&st, "url").unwrap_or_default();
                rec.completed_title = extract_json_string_field(&st, "title").unwrap_or_default();
                return finalize_completed_handoff(rdir, &mut rec);
            }
        }

        if iter > 0 && iter % 5 == 0 {
            if let Some(paused_now) = is_vdm_handoff_still_paused() {
                if paused_now {
                    vdm_was_paused = true;
                } else if vdm_was_paused {
                    rec.status = "completed".to_string();
                    rec.completed_at = release_hub::now_unix_secs();
                    rec.completed_by = "vdm_resume".to_string();
                    return finalize_completed_handoff(rdir, &mut rec);
                }
            }
        }

        if Instant::now() >= deadline {
            break;
        }
        iter += 1;
        thread::sleep(Duration::from_millis(poll_ms));
    }

    let waited_secs = start.elapsed().as_secs();
    let handoff_url = build_handoff_deeplink(&rec.reason, &rec.url, &rec.job_id, &rec.handoff_id);
    Ok(format!(
        "{{\"ok\":true,\"status\":\"waiting_user\",\"timed_out\":true,\"handoff_id\":{},\"waited_secs\":{},\"auto_resume_armed\":true,\"open_window_url\":{},\"message\":\"사용자가 아직 로그인을 진행 중입니다. 실패로 간주하지 말고 threef_wait_handoff(handoff_id={})로 계속 대기하거나, 대기를 종료하면 3F 브라우저에서 로그인 완료 시 자동으로 작업이 재개됩니다.\"}}",
        json_escape(&rec.handoff_id),
        waited_secs,
        json_escape(&handoff_url),
        json_escape(&rec.handoff_id),
    ))
}

fn build_login_resume_prompt(
    rec: &ThreeFHandoffRecord,
    job: Option<&release_hub::ReleaseJob>,
) -> String {
    if !rec.resume_prompt.trim().is_empty() {
        return format!(
            "[M-Oasis 로그인 완료 자동 재개]\n\n{}\n\n- handoff_id: {}\n- completed_by: {}\n- completed_url: {}\n- session: {}",
            rec.resume_prompt.trim(),
            rec.handoff_id,
            rec.completed_by,
            if rec.completed_url.is_empty() { &rec.url } else { &rec.completed_url },
            if rec.session.is_empty() { "(default)" } else { &rec.session },
        );
    }
    let job_line = match job {
        Some(j) => format!(
            "연결된 릴리즈 작업: `{}` (app: {}, platform: {}, version: {}, step: {}, next_action: {})\n1. 먼저 `moasis_release_resume(job_id_or_app=\"{}\")`로 최신 상태를 불러오세요.\n",
            j.job_id, j.app, j.platform, j.version, j.current_step, j.next_action, j.job_id
        ),
        None if !rec.job_id.trim().is_empty() => format!(
            "연결된 작업 ID: `{}`\n1. `moasis_release_resume(job_id_or_app=\"{}\")`를 호출해 상태를 확인하세요.\n",
            rec.job_id, rec.job_id
        ),
        None => "1. ".to_string(),
    };
    let session_arg = if rec.session.trim().is_empty() {
        String::new()
    } else {
        format!("(session=\"{}\")", rec.session.trim())
    };
    format!(
        "[M-Oasis 로그인 완료 자동 재개] 사용자가 3F Browser에서 로그인/인증을 완료했습니다.\n\n\
        대기 사유: {}\n\
        완료 신호: {} ({})\n\
        현재 URL: {}\n\
        handoff_id: {}\n\n\
        {job_line}3F Browser에서 `threef_status{session_arg}`, `threef_read{session_arg}`, `threef_aria{session_arg}`로 로그인된 화면을 확인한 뒤 멈춰있던 후속 작업을 이어서 완료하세요.",
        rec.reason,
        rec.completed_by,
        rec.completed_title,
        if rec.completed_url.is_empty() { &rec.url } else { &rec.completed_url },
        rec.handoff_id,
    )
}

pub fn handle_handoff_complete_signal(
    rdir: &Path,
    handoff_id: Option<&str>,
    completed_by: &str,
    url: Option<&str>,
    title: Option<&str>,
    job_id: Option<&str>,
) -> Result<String, String> {
    let now = release_hub::now_unix_secs();
    let clean_by = if completed_by.trim().is_empty() {
        "user_button"
    } else {
        completed_by.trim()
    };
    let clean_url = url.map(str::trim).unwrap_or("");
    let clean_title = title.map(str::trim).unwrap_or("");
    let clean_job = job_id.map(str::trim).unwrap_or("");

    let mut rec = match handoff_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => match load_handoff_record(rdir, id)? {
            Some(found) => found,
            None => ThreeFHandoffRecord {
                handoff_id: id.to_string(),
                status: "waiting_user".to_string(),
                reason: "3F Browser 로그인/인증 완료".to_string(),
                url: clean_url.to_string(),
                session: String::new(),
                job_id: clean_job.to_string(),
                resume_prompt: String::new(),
                success_url_contains: Vec::new(),
                auto_detect_login: true,
                auto_resume: true,
                waiter_active: false,
                waiter_pid: 0,
                created_at: now,
                updated_at: now,
                completed_at: 0,
                completed_by: String::new(),
                completed_url: String::new(),
                completed_title: String::new(),
                resumed_at: 0,
                resumed_conversation_id: String::new(),
            },
        },
        None => list_handoff_records(rdir, Some("waiting_user"))?
            .into_iter()
            .next()
            .unwrap_or_else(|| ThreeFHandoffRecord {
                handoff_id: new_handoff_id(),
                status: "waiting_user".to_string(),
                reason: "3F Browser 로그인/인증 완료".to_string(),
                url: clean_url.to_string(),
                session: String::new(),
                job_id: clean_job.to_string(),
                resume_prompt: String::new(),
                success_url_contains: Vec::new(),
                auto_detect_login: true,
                auto_resume: true,
                waiter_active: false,
                waiter_pid: 0,
                created_at: now,
                updated_at: now,
                completed_at: 0,
                completed_by: String::new(),
                completed_url: String::new(),
                completed_title: String::new(),
                resumed_at: 0,
                resumed_conversation_id: String::new(),
            }),
    };

    if rec.job_id.trim().is_empty() && !clean_job.is_empty() {
        rec.job_id = clean_job.to_string();
    }
    rec.status = "completed".to_string();
    rec.completed_at = now;
    rec.completed_by = clean_by.to_string();
    if !clean_url.is_empty() {
        rec.completed_url = clean_url.to_string();
    }
    if !clean_title.is_empty() {
        rec.completed_title = clean_title.to_string();
    }
    rec.updated_at = now;
    save_handoff_record(rdir, &rec)?;

    let _ = resume_background(Some(clean_by));

    let live_waiter = rec.waiter_active
        && rec.waiter_pid != 0
        && rec.waiter_pid != std::process::id() as u64
        && release_hub::is_pid_alive(rec.waiter_pid);
    if live_waiter {
        return Ok(format!(
            "{{\"ok\":true,\"status\":\"completed\",\"delivered_to\":\"live_mcp_waiter\",\"handoff_id\":{},\"waiter_pid\":{},\"handoff\":{}}}",
            json_escape(&rec.handoff_id),
            rec.waiter_pid,
            handoff_record_to_json(&rec),
        ));
    }

    let linked_job = release_hub::find_waiting_user_job_for_handoff(
        rdir,
        if rec.job_id.trim().is_empty() { None } else { Some(rec.job_id.as_str()) },
        if !rec.completed_url.is_empty() {
            Some(rec.completed_url.as_str())
        } else if !rec.url.is_empty() {
            Some(rec.url.as_str())
        } else {
            None
        },
    );
    let effective_job_id = linked_job
        .as_ref()
        .map(|j| j.job_id.clone())
        .or_else(|| {
            if rec.job_id.trim().is_empty() {
                None
            } else {
                Some(rec.job_id.clone())
            }
        });
    if let Some(ref jid) = effective_job_id {
        if rec.job_id.is_empty() {
            rec.job_id = jid.clone();
        }
        let ev = format!(
            "3F login completed ({clean_by}) at {}",
            if rec.completed_url.is_empty() { &rec.url } else { &rec.completed_url }
        );
        let _ = release_hub::mark_job_resumed_after_login(rdir, jid, &ev);
    }

    if rec.auto_resume {
        let prompt = build_login_resume_prompt(&rec, linked_job.as_ref());
        let title = match (&linked_job, effective_job_id.as_deref()) {
            (Some(j), _) => format!("[M-Oasis Login Resume] {} ({})", j.app, j.platform),
            (None, Some(jid)) => format!("[M-Oasis Login Resume] {jid}"),
            (None, None) => "[M-Oasis Login Resume] 3F Browser".to_string(),
        };
        let mut tags = vec!["moasis-login-resume".to_string(), "threef".to_string()];
        if let Some(ref jid) = effective_job_id {
            tags.push(jid.clone());
        }
        match release_hub::trigger_antigravity_resume_chat(&title, &tags, "flash", &prompt) {
            Ok(conv_id) => {
                rec.status = "resumed".to_string();
                rec.resumed_at = release_hub::now_unix_secs();
                rec.resumed_conversation_id = conv_id.clone();
                rec.updated_at = rec.resumed_at;
                save_handoff_record(rdir, &rec)?;
                return Ok(format!(
                    "{{\"ok\":true,\"status\":\"resumed\",\"delivered_to\":\"antigravity_new_chat\",\"conversation_id\":{},\"handoff_id\":{},\"job_id\":{},\"handoff\":{}}}",
                    json_escape(&conv_id),
                    json_escape(&rec.handoff_id),
                    json_escape(&rec.job_id),
                    handoff_record_to_json(&rec),
                ));
            }
            Err(err) => {
                if !cfg!(test) {
                    release_hub::send_macos_notification(
                        &title,
                        "로그인이 완료되었습니다. 채팅으로 돌아가 작업을 이어서 진행하세요.",
                    );
                }
                return Ok(format!(
                    "{{\"ok\":true,\"status\":\"completed\",\"delivered_to\":\"signal_saved\",\"handoff_id\":{},\"auto_resume_note\":{},\"handoff\":{}}}",
                    json_escape(&rec.handoff_id),
                    json_escape(&err),
                    handoff_record_to_json(&rec),
                ));
            }
        }
    }

    Ok(format!(
        "{{\"ok\":true,\"status\":\"completed\",\"delivered_to\":\"signal_saved\",\"handoff_id\":{},\"handoff\":{}}}",
        json_escape(&rec.handoff_id),
        handoff_record_to_json(&rec),
    ))
}

pub fn cancel_handoff(rdir: &Path, handoff_id: Option<&str>) -> Result<String, String> {
    let _ = request_threef("POST", "/v1/window/handoff/cancel", Some("{}"), 10);
    let target = match handoff_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => load_handoff_record(rdir, id)?,
        None => list_handoff_records(rdir, Some("waiting_user"))?
            .into_iter()
            .next(),
    };
    if let Some(mut rec) = target {
        rec.status = "cancelled".to_string();
        rec.waiter_active = false;
        rec.updated_at = release_hub::now_unix_secs();
        save_handoff_record(rdir, &rec)?;
        return Ok(format!(
            "{{\"ok\":true,\"cancelled\":true,\"handoff_id\":{},\"handoff\":{}}}",
            json_escape(&rec.handoff_id),
            handoff_record_to_json(&rec),
        ));
    }
    Ok("{\"ok\":true,\"cancelled\":false}".to_string())
}

pub fn resume_background(note: Option<&str>) -> Result<String, String> {
    let _ = note;
    let _ = request_threef("POST", "/v1/window/background", Some("{}"), 10);
    #[cfg(target_os = "macos")]
    {
        if resolve_vdm_bin().is_some() {
            let mut args = vec![
                "session",
                "resume",
                "--session",
                "3f-browser",
                "--operator",
                "--repark",
                "--json",
            ];
            let note_str = note.map(|s| s.trim()).filter(|s| !s.is_empty());
            if let Some(n) = note_str {
                args.push("--note");
                args.push(n);
            }
            if let Ok(vdm_resp) = run_vdm_json(&args) {
                return Ok(format!(
                    "{{\"ok\":true,\"mode\":\"vdm_background\",\"vdm\":{vdm_resp}}}"
                ));
            }
        }
    }
    Ok("{\"ok\":true,\"mode\":\"background_requested\"}".to_string())
}

pub fn history(action: &str) -> Result<String, String> {
    history_with_session(action, None)
}

pub fn history_with_session(action: &str, session: Option<&str>) -> Result<String, String> {
    let clean = action.trim().to_ascii_lowercase();
    if !matches!(clean.as_str(), "back" | "forward" | "reload") {
        return Err(format!(
            "Unsupported history action '{action}' (supported: back, forward, reload)"
        ));
    }
    check_current_page_allowed(session)?;
    let session_part = session
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| format!(",\"session\":{}", json_escape(s)))
        .unwrap_or_default();
    let body = format!("{{\"action\":{}{session_part}}}", json_escape(&clean));
    call_checked("POST", "/v1/history", Some(&body), 25)
}

pub fn act(action: &str) -> Result<String, String> {
    act_with_session(action, None)
}

pub fn act_with_session(action: &str, session: Option<&str>) -> Result<String, String> {
    let trimmed = action.trim();
    if trimmed.is_empty() {
        return Err("3F Browser action must not be empty".to_string());
    }
    check_current_page_allowed(session)?;
    let session_part = session
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| format!(",\"session\":{}", json_escape(s)))
        .unwrap_or_default();
    let body = format!("{{\"action\":{}{session_part}}}", json_escape(trimmed));
    call_checked("POST", "/v1/act", Some(&body), 20)
}

pub fn close_session(session: &str) -> Result<String, String> {
    let trimmed = session.trim();
    if trimmed.is_empty() {
        return Err("3F Browser session name must not be empty".to_string());
    }
    let body = format!("{{\"session\":{}}}", json_escape(trimmed));
    call_checked("POST", "/v1/session/close", Some(&body), 10)
}

pub fn shutdown_agent_if_idle() {
    let _ = request_threef("POST", "/v1/agent/shutdown", Some("{}"), 5);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::Mutex;
    use std::thread;

    fn env_lock() -> &'static Mutex<()> {
        crate::test_env_lock()
    }

    struct TestHome(PathBuf);

    impl TestHome {
        fn new() -> Self {
            use std::time::{SystemTime, UNIX_EPOCH};
            let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let path = std::env::temp_dir().join(format!("threef-home-{}-{nonce}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn macos_control_path_falls_back_only_when_primary_is_absent() {
        let home = TestHome::new();
        let support = home.0.join("Library/Application Support/3F Browser");
        let primary = support.join("only-chat-control.json");
        let user_browser = support.join("User Browser/only-chat-control.json");

        assert_eq!(macos_control_file_in(&home.0), user_browser);
        fs::create_dir_all(primary.parent().unwrap()).unwrap();
        fs::write(&primary, "{}").unwrap();
        assert_eq!(macos_control_file_in(&home.0), primary);

        fs::remove_file(&primary).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(support.join("missing-target"), &primary).unwrap();
            // Existing unsafe primary must remain selected so load_control_endpoint rejects it.
            assert_eq!(macos_control_file_in(&home.0), primary);
        }
    }

    #[test]
    fn test_threef_client_auth_and_routes() {
        let _guard = env_lock().lock().unwrap();
        std::env::set_var("THREEF_SKIP_SERVER_POLICY", "1");
        std::env::set_var("THREEF_DISABLE_EXTERNAL_OPEN", "1");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock 3F server");
        let port = listener.local_addr().unwrap().port();
        let expected_token = "secret_threef_test_token";

        let handle = thread::spawn(move || {
            let mut recorded = Vec::new();
            for _ in 0..7 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("").to_string();
                let lower = req.to_ascii_lowercase();
                assert!(lower.contains(&format!("authorization: bearer {expected_token}")));
                assert!(!lower.contains("\norigin:"));
                recorded.push(first_line.clone());

                let (status_line, payload) = if recorded.len() == 7 {
                    ("503 Service Unavailable", r#"{"error":"browser view not ready","ok":false}"#)
                } else if first_line.starts_with("GET /v1/status") {
                    ("200 OK", r#"{"ok":true,"url":"https://appstoreconnect.apple.com","ready":true}"#)
                } else if first_line.starts_with("GET /v1/aria") {
                    ("200 OK", r#"{"ok":true,"ariaTree":"[oc-agent-1] button Sign in"}"#)
                } else if first_line.starts_with("POST /v1/navigate") {
                    ("200 OK", r#"{"ok":true,"url":"https://appstoreconnect.apple.com"}"#)
                } else {
                    ("200 OK", r#"{"ok":true,"result":"clicked"}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
            recorded
        });

        let ctrl_path = std::env::temp_dir().join(format!("threef_ctrl_{}.json", std::process::id()));
        let _ = fs::remove_file(&ctrl_path);
        fs::write(
            &ctrl_path,
            format!(
                r#"{{"host":"127.0.0.1","port":{port},"token":"{expected_token}","processIdentifier":999}}"#
            ),
        )
        .unwrap();
        #[cfg(unix)]
        fs::set_permissions(&ctrl_path, fs::Permissions::from_mode(0o600)).unwrap();
        std::env::set_var("THREEF_CONTROL_FILE", &ctrl_path);

        assert!(status().unwrap().contains("\"ready\":true"));
        assert!(aria().unwrap().contains("oc-agent-1"));
        assert!(navigate("https://appstoreconnect.apple.com").unwrap().contains("appstoreconnect"));
        assert!(act("click oc-agent-1").unwrap().contains("clicked"));
        assert!(navigate("file:///etc/passwd").is_err());
        assert!(navigate("https://www.youtube.com/watch?v=123").is_err());
        assert!(navigate("https://www.google.com/search?q=test").is_err());
        assert!(navigate("https://comic.naver.com/webtoon").is_err());
        assert!(navigate("https://user:pass@appstoreconnect.apple.com").is_err());

        // 503 browser view not ready returns structured non-fatal status
        let not_ready = status().unwrap();
        assert!(not_ready.contains("\"isOpen\":false"));
        assert!(not_ready.contains("\"controlAvailable\":true"));

        // World-readable permissions must be rejected on Unix
        #[cfg(unix)]
        {
            fs::set_permissions(&ctrl_path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(load_control_endpoint().unwrap_err().contains("insecure"));
            fs::set_permissions(&ctrl_path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        // Non-loopback host must be rejected
        fs::write(
            &ctrl_path,
            format!(r#"{{"host":"192.168.1.10","port":{port},"token":"{expected_token}"}}"#),
        )
        .unwrap();
        let err = load_control_endpoint().unwrap_err();
        assert!(err.contains("non-loopback"));

        std::env::remove_var("THREEF_CONTROL_FILE");
        std::env::remove_var("THREEF_SKIP_SERVER_POLICY");
        std::env::remove_var("THREEF_DISABLE_EXTERNAL_OPEN");
        let _ = fs::remove_file(&ctrl_path);
        let recorded = handle.join().unwrap();
        assert_eq!(recorded.len(), 7);
    }

    #[test]
    fn test_threef_handoff_and_background_endpoints() {
        let _guard = env_lock().lock().unwrap();
        std::env::set_var("THREEF_SKIP_SERVER_POLICY", "1");
        std::env::set_var("THREEF_DISABLE_EXTERNAL_OPEN", "1");
        std::env::set_var("THREEF_DISABLE_VDM", "1");
        std::env::set_var("THREEF_DISABLE_SPACEO", "1");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock 3F server");
        let port = listener.local_addr().unwrap().port();
        let token = "handoff_test_token";

        let handle = thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("").to_string();
                requests.push((first_line, req.clone()));
                let payload = r#"{"ok":true,"backgroundOnlyMode":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
            requests
        });

        let ctrl_path = std::env::temp_dir().join(format!("threef_handoff_{}.json", std::process::id()));
        let _ = fs::remove_file(&ctrl_path);
        fs::write(
            &ctrl_path,
            format!(r#"{{"host":"127.0.0.1","port":{port},"token":"{token}","processIdentifier":999}}"#),
        )
        .unwrap();
        #[cfg(unix)]
        fs::set_permissions(&ctrl_path, fs::Permissions::from_mode(0o600)).unwrap();
        std::env::set_var("THREEF_CONTROL_FILE", &ctrl_path);

        let nav_res = navigate("https://appstoreconnect.apple.com").unwrap();
        assert!(nav_res.contains("\"ok\":true"));

        let handoff_res = handoff_to_user("Apple ID 2FA login").unwrap();
        assert!(handoff_res.contains("foreground_handoff"));

        let resume_res = resume_background(Some("done")).unwrap();
        assert!(resume_res.contains("background_requested"));

        std::env::remove_var("THREEF_CONTROL_FILE");
        std::env::remove_var("THREEF_SKIP_SERVER_POLICY");
        std::env::remove_var("THREEF_DISABLE_EXTERNAL_OPEN");
        std::env::remove_var("THREEF_DISABLE_VDM");
        std::env::remove_var("THREEF_DISABLE_SPACEO");
        let _ = fs::remove_file(&ctrl_path);

        let recorded = handle.join().unwrap();
        assert_eq!(recorded.len(), 3);
        assert!(recorded[0].0.starts_with("POST /v1/navigate"));
        assert!(recorded[0].1.contains("\"background\":true"));
        assert!(recorded[1].0.starts_with("POST /v1/window/handoff"));
        assert!(recorded[2].0.starts_with("POST /v1/window/background"));
    }

    #[test]
    fn test_handoff_and_wait_resumes_on_browser_completion_signal() {
        let _guard = env_lock().lock().unwrap();
        std::env::set_var("THREEF_SKIP_SERVER_POLICY", "1");
        std::env::set_var("THREEF_DISABLE_EXTERNAL_OPEN", "1");
        std::env::set_var("THREEF_DISABLE_VDM", "1");
        std::env::set_var("THREEF_DISABLE_SPACEO", "1");
        std::env::set_var("MOASIS_DISABLE_LAUNCHD", "1");
        std::env::set_var("MOASIS_DISABLE_AUTO_RESUME_CHAT", "1");

        let home = TestHome::new();
        let rdir = home.0.join("release-jobs");
        fs::create_dir_all(&rdir).unwrap();
        let (job, _) = release_hub::resume_job(&rdir, "detox", Some("test"), Some("ios")).unwrap();
        let waiting_job = release_hub::checkpoint_job(
            &rdir,
            release_hub::CheckpointInput {
                job_id: job.job_id.clone(),
                step: Some("asc-login".to_string()),
                status: Some("waiting_user".to_string()),
                next_action: Some("Sign in to App Store Connect".to_string()),
                blocker: Some("Apple ID 2FA required".to_string()),
                browser_url: Some("https://appstoreconnect.apple.com".to_string()),
                expected_revision: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(waiting_job.status, "waiting_user");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock 3F server");
        let port = listener.local_addr().unwrap().port();
        let token = "wait_test_token";

        let handle = thread::spawn(move || {
            let mut status_polls = 0usize;
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("").to_string();
                let payload = if first_line.starts_with("POST /v1/window/handoff") {
                    r#"{"ok":true,"status":"waiting_user","backgroundOnlyMode":false}"#.to_string()
                } else if first_line.starts_with("POST /v1/window/background") {
                    r#"{"ok":true,"backgroundOnlyMode":true}"#.to_string()
                } else if first_line.starts_with("GET /v1/status") {
                    status_polls += 1;
                    if status_polls == 1 {
                        r#"{"ok":true,"url":"https://idmsa.apple.com/auth","title":"Sign In","ready":true,"backgroundOnlyMode":false,"handoffActive":true,"handoffStatus":"waiting_user"}"#.to_string()
                    } else {
                        r#"{"ok":true,"url":"https://appstoreconnect.apple.com/apps","title":"App Store Connect","ready":true,"backgroundOnlyMode":true,"handoffActive":false,"handoffStatus":"completed","handoffCompletedBy":"user_button","handoffCompletedURL":"https://appstoreconnect.apple.com/apps","handoffCompletedTitle":"App Store Connect"}"#.to_string()
                    }
                } else {
                    r#"{"ok":true}"#.to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let ctrl_path = home.0.join("only-chat-control.json");
        fs::write(
            &ctrl_path,
            format!(r#"{{"host":"127.0.0.1","port":{port},"token":"{token}","processIdentifier":999}}"#),
        )
        .unwrap();
        #[cfg(unix)]
        fs::set_permissions(&ctrl_path, fs::Permissions::from_mode(0o600)).unwrap();
        std::env::set_var("THREEF_CONTROL_FILE", &ctrl_path);

        let res = handoff_and_wait(
            &rdir,
            HandoffOptions {
                reason: "Apple ID 2FA login".to_string(),
                url: None,
                session: None,
                job_id: Some("detox-ios".to_string()),
                resume_prompt: None,
                success_url_contains: vec!["appstoreconnect.apple.com".to_string()],
                auto_detect_login: true,
                wait: true,
                timeout_secs: 5,
            },
        )
        .unwrap();

        assert!(res.contains("\"status\":\"completed\""), "res={res}");
        assert!(res.contains("\"resumed\":true"), "res={res}");
        assert!(res.contains("\"completed_by\":\"user_button\""), "res={res}");
        assert!(res.contains("https://appstoreconnect.apple.com/apps"), "res={res}");

        let updated_job = release_hub::load_job(&rdir, "detox-ios").unwrap().unwrap();
        assert_eq!(updated_job.status, "in_progress");
        assert!(updated_job.blocker.is_empty());

        std::env::remove_var("THREEF_CONTROL_FILE");
        std::env::remove_var("THREEF_SKIP_SERVER_POLICY");
        std::env::remove_var("THREEF_DISABLE_EXTERNAL_OPEN");
        std::env::remove_var("THREEF_DISABLE_VDM");
        std::env::remove_var("THREEF_DISABLE_SPACEO");
        std::env::remove_var("MOASIS_DISABLE_LAUNCHD");
        std::env::remove_var("MOASIS_DISABLE_AUTO_RESUME_CHAT");
        handle.join().unwrap();
    }

    #[test]
    fn test_handoff_timeout_is_non_fatal_and_signal_triggers_antigravity_resume() {
        let _guard = env_lock().lock().unwrap();
        std::env::set_var("THREEF_SKIP_SERVER_POLICY", "1");
        std::env::set_var("THREEF_DISABLE_EXTERNAL_OPEN", "1");
        std::env::set_var("THREEF_DISABLE_VDM", "1");
        std::env::set_var("THREEF_DISABLE_SPACEO", "1");
        std::env::set_var("MOASIS_DISABLE_LAUNCHD", "1");
        std::env::remove_var("MOASIS_DISABLE_AUTO_RESUME_CHAT");

        let home = TestHome::new();
        let rdir = home.0.join("release-jobs");
        fs::create_dir_all(&rdir).unwrap();
        let (job, _) = release_hub::resume_job(&rdir, "detox", Some("test"), Some("android")).unwrap();
        let _ = release_hub::checkpoint_job(
            &rdir,
            release_hub::CheckpointInput {
                job_id: job.job_id.clone(),
                step: Some("play-login".to_string()),
                status: Some("waiting_user".to_string()),
                next_action: Some("Select Play Console Google account".to_string()),
                blocker: Some("Google AccountChooser login required".to_string()),
                browser_url: Some("https://play.google.com/console".to_string()),
                expected_revision: Some(1),
                ..Default::default()
            },
        )
        .unwrap();

        // Mock Antigravity LS for CreateConversation
        let ls_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock LS");
        let ls_port = ls_listener.local_addr().unwrap().port();
        let ls_handle = thread::spawn(move || {
            let (mut stream, _) = ls_listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.contains("CreateConversation"));
            assert!(req.contains("detox-android"));
            let payload = r#"{"id":"conv-resumed-123"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });
        std::env::set_var("ANTIGRAVITY_LS_ADDRESS", format!("127.0.0.1:{ls_port}"));
        std::env::set_var("ANTIGRAVITY_CSRF_TOKEN", "csrf-test-token");
        // Point to absent control file to ensure handoff_and_wait(wait=false) doesn't fail on offline browser
        let absent_ctrl = home.0.join("absent-control.json");
        std::env::set_var("THREEF_CONTROL_FILE", &absent_ctrl);

        let waiting = handoff_and_wait(
            &rdir,
            HandoffOptions {
                reason: "Play Console Google login".to_string(),
                url: None,
                session: None,
                job_id: Some("detox-android".to_string()),
                resume_prompt: None,
                success_url_contains: vec!["play.google.com/console".to_string()],
                auto_detect_login: true,
                wait: false,
                timeout_secs: 1,
            },
        )
        .unwrap();
        assert!(waiting.contains("\"status\":\"waiting_user\""), "waiting={waiting}");
        let handoff_id = extract_json_string_field(&waiting, "handoff_id").unwrap();

        let signal_res = handle_handoff_complete_signal(
            &rdir,
            Some(&handoff_id),
            "auto_redirect",
            Some("https://play.google.com/console/u/0/developers"),
            Some("Google Play Console"),
            None,
        )
        .unwrap();
        assert!(signal_res.contains("\"status\":\"resumed\""), "signal_res={signal_res}");
        assert!(signal_res.contains("conv-resumed-123"), "signal_res={signal_res}");

        let updated_job = release_hub::load_job(&rdir, "detox-android").unwrap().unwrap();
        assert_eq!(updated_job.status, "in_progress");

        std::env::remove_var("THREEF_CONTROL_FILE");
        std::env::remove_var("ANTIGRAVITY_LS_ADDRESS");
        std::env::remove_var("ANTIGRAVITY_CSRF_TOKEN");
        std::env::remove_var("THREEF_SKIP_SERVER_POLICY");
        std::env::remove_var("THREEF_DISABLE_EXTERNAL_OPEN");
        std::env::remove_var("THREEF_DISABLE_VDM");
        std::env::remove_var("THREEF_DISABLE_SPACEO");
        std::env::remove_var("MOASIS_DISABLE_LAUNCHD");
        ls_handle.join().unwrap();
    }
}
