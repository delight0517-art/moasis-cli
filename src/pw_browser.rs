use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::{decode_chunked, extract_json_string_field, extract_json_u64_field, json_escape, threef_browser};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PwEndpoint {
    pub host: String,
    pub port: u16,
    pub token: String,
}

fn home_dir() -> PathBuf {
    crate::user_home_dir()
}

pub fn default_control_file() -> PathBuf {
    if let Ok(path) = std::env::var("MOASIS_PW_CONTROL_FILE") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    home_dir().join(".local/share/moasis/pw-control.json")
}

pub fn default_bridge_script() -> PathBuf {
    if let Ok(path) = std::env::var("MOASIS_PW_BRIDGE_SCRIPT") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    home_dir().join(".local/share/moasis/pw_bridge.mjs")
}

fn default_log_file() -> PathBuf {
    home_dir().join(".local/share/moasis/pw-bridge.log")
}

pub fn load_endpoint_from(path: &Path) -> Result<PwEndpoint, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("Playwright bridge control file not found at {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "Refusing symlink Playwright bridge control file at {}",
            path.display()
        ));
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "Playwright bridge control path is not a regular file: {}",
            path.display()
        ));
    }
    if meta.len() > 4096 {
        return Err(format!(
            "Playwright bridge control file too large ({} bytes)",
            meta.len()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "Playwright bridge control file {} has insecure permissions {:o} (must disallow group/other access)",
                path.display(),
                mode
            ));
        }
    }

    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read Playwright control file {}: {e}", path.display()))?;
    let port_u64 = extract_json_u64_field(&raw, "port")
        .ok_or_else(|| "Playwright control file missing valid port".to_string())?;
    let port = u16::try_from(port_u64)
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| format!("Invalid Playwright bridge port {port_u64}"))?;
    let token = extract_json_string_field(&raw, "token")
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| "Playwright control file missing valid token".to_string())?;

    Ok(PwEndpoint {
        host: "127.0.0.1".to_string(),
        port,
        token,
    })
}

pub fn request_with_endpoint(
    ep: &PwEndpoint,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout_secs: u64,
) -> Result<(u16, String), String> {
    let addr = format!("{}:{}", ep.host, ep.port);
    let mut stream = TcpStream::connect(&addr)
        .map_err(|e| format!("Failed to connect to Playwright bridge at {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(timeout_secs)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let host_header = format!("127.0.0.1:{}", ep.port);
    let payload = body.unwrap_or("");
    let content_headers = if body.is_some() {
        format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        )
    } else {
        String::new()
    };

    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nAuthorization: Bearer {}\r\n{content_headers}Connection: close\r\n\r\n{payload}",
        ep.token
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("Failed to send request to Playwright bridge: {e}"))?;

    let mut resp = Vec::new();
    stream
        .read_to_end(&mut resp)
        .map_err(|e| format!("Failed to read response from Playwright bridge: {e}"))?;

    let raw = String::from_utf8_lossy(&resp);
    let (headers, body_part) = raw
        .split_once("\r\n\r\n")
        .or_else(|| raw.split_once("\n\n"))
        .ok_or_else(|| "Malformed HTTP response from Playwright bridge".to_string())?;
    let status_line = headers.lines().next().unwrap_or("");
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("Unexpected status line from Playwright bridge: {status_line}"))?;
    let headers_lower = headers.to_ascii_lowercase();
    let decoded = if headers_lower.contains("transfer-encoding: chunked") {
        let bytes = decode_chunked(body_part.as_bytes())?;
        String::from_utf8_lossy(&bytes).to_string()
    } else {
        body_part.to_string()
    };
    Ok((code, decoded))
}

fn resolve_node_binary() -> String {
    if let Ok(bin) = std::env::var("MOASIS_PW_NODE") {
        if !bin.trim().is_empty() {
            return bin;
        }
    }
    if cfg!(target_os = "windows") {
        let local_app = std::env::var("LOCALAPPDATA").unwrap_or_default();
        for candidate in [
            r"C:\Program Files\nodejs\node.exe".to_string(),
            r"C:\Program Files (x86)\nodejs\node.exe".to_string(),
            format!("{local_app}\\Programs\\nodejs\\node.exe"),
        ] {
            if Path::new(&candidate).is_file() {
                return candidate;
            }
        }
    } else if Path::new("/opt/homebrew/bin/node").is_file() {
        return "/opt/homebrew/bin/node".to_string();
    }
    "node".to_string()
}

fn try_live_endpoint() -> Option<PwEndpoint> {
    let ep = load_endpoint_from(&default_control_file()).ok()?;
    match request_with_endpoint(&ep, "GET", "/v1/status", None, 2) {
        Ok((200, _)) => Some(ep),
        _ => None,
    }
}

fn sanitize_session_param(session: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = session.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if clean.is_empty() {
        return Err("Invalid Playwright session name".to_string());
    }
    Ok(Some(clean))
}

struct StartupLockGuard(PathBuf);

impl Drop for StartupLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn ensure_running() -> Result<PwEndpoint, String> {
    if let Some(ep) = try_live_endpoint() {
        return Ok(ep);
    }

    let script = default_bridge_script();
    if !script.is_file() {
        return Err(format!(
            "Playwright bridge script not found at {}",
            script.display()
        ));
    }

    let control_file = default_control_file();
    if let Some(parent) = control_file.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let lock_path = control_file.with_extension("lock");
    let mut lock_guard: Option<StartupLockGuard> = None;
    for _ in 0..48 {
        if let Some(ep) = try_live_endpoint() {
            return Ok(ep);
        }
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(_) => {
                lock_guard = Some(StartupLockGuard(lock_path.clone()));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                thread::sleep(Duration::from_millis(250));
            }
            Err(_) => break,
        }
    }

    if let Some(ep) = try_live_endpoint() {
        drop(lock_guard);
        return Ok(ep);
    }

    let log_path = default_log_file();
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let stderr_stdio = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());
    let stdout_stdio = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());

    let node_bin = resolve_node_binary();
    Command::new(&node_bin)
        .arg(&script)
        .stdin(Stdio::null())
        .stdout(stdout_stdio)
        .stderr(stderr_stdio)
        .spawn()
        .map_err(|e| format!("Failed to start Playwright bridge via {node_bin}: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        if let Some(ep) = try_live_endpoint() {
            drop(lock_guard);
            return Ok(ep);
        }
        thread::sleep(Duration::from_millis(250));
    }

    drop(lock_guard);
    Err(format!(
        "Timed out waiting for Playwright Edge bridge to become ready (check {})",
        log_path.display()
    ))
}

fn call_json(
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout_secs: u64,
) -> Result<String, String> {
    let ep = ensure_running()?;
    let (code, resp_body) = request_with_endpoint(&ep, method, path, body, timeout_secs)?;
    if code >= 400 {
        return Err(format!(
            "Playwright bridge {method} {path} returned HTTP {code}: {}",
            resp_body.trim()
        ));
    }
    Ok(resp_body)
}

pub fn status() -> Result<String, String> {
    if let Some(ep) = try_live_endpoint() {
        let (_, body) = request_with_endpoint(&ep, "GET", "/v1/status", None, 4)?;
        return Ok(body);
    }
    Ok(r#"{"ok":true,"running":false,"engine":"playwright-msedge"}"#.to_string())
}

pub fn navigate(url: &str, session: Option<&str>) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("url cannot be empty".to_string());
    }
    threef_browser::check_url_policy(trimmed)?;
    let sess = sanitize_session_param(session)?;
    let body = match sess {
        Some(s) => format!(r#"{{"url":{},"session":{}}}"#, json_escape(trimmed), json_escape(&s)),
        None => format!(r#"{{"url":{}}}"#, json_escape(trimmed)),
    };
    call_json("POST", "/v1/navigate", Some(&body), 30)
}

pub fn switch_tab(index: u64) -> Result<String, String> {
    let body = format!(r#"{{"index":{index}}}"#);
    call_json("POST", "/v1/tab", Some(&body), 15)
}

pub fn aria(session: Option<&str>) -> Result<String, String> {
    let sess = sanitize_session_param(session)?;
    let path = match sess {
        Some(s) => format!("/v1/aria?session={s}"),
        None => "/v1/aria".to_string(),
    };
    call_json("GET", &path, None, 30)
}

pub fn read_page(session: Option<&str>) -> Result<String, String> {
    let sess = sanitize_session_param(session)?;
    let path = match sess {
        Some(s) => format!("/v1/read?session={s}"),
        None => "/v1/read".to_string(),
    };
    call_json("GET", &path, None, 30)
}

pub fn act(action: &str, session: Option<&str>) -> Result<String, String> {
    let trimmed = action.trim();
    if trimmed.is_empty() {
        return Err("action cannot be empty".to_string());
    }
    let sess = sanitize_session_param(session)?;
    let body = match sess {
        Some(s) => format!(r#"{{"action":{},"session":{}}}"#, json_escape(trimmed), json_escape(&s)),
        None => format!(r#"{{"action":{}}}"#, json_escape(trimmed)),
    };
    call_json("POST", "/v1/act", Some(&body), 30)
}

pub fn close(session: Option<&str>) -> Result<String, String> {
    let Some(ep) = try_live_endpoint() else {
        return Ok(r#"{"ok":true,"closed":false,"reason":"not running"}"#.to_string());
    };
    let sess = sanitize_session_param(session)?;
    let payload = match sess {
        Some(s) => format!(r#"{{"session":{}}}"#, json_escape(&s)),
        None => "{}".to_string(),
    };
    let (code, body) = request_with_endpoint(&ep, "POST", "/v1/close", Some(&payload), 5)?;
    if code >= 400 {
        return Err(format!(
            "Playwright bridge POST /v1/close returned HTTP {code}: {}",
            body.trim()
        ));
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "moasis_pw_test_{}_{}_{}",
            name,
            std::process::id(),
            crate::release_hub::now_unix_secs()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn load_endpoint_from_validates_file_and_permissions() {
        let dir = temp_dir("endpoint");
        let path = dir.join("pw-control.json");
        fs::write(&path, r#"{"port":61234,"token":"abc-123"}"#).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            let err = load_endpoint_from(&path).unwrap_err();
            assert!(err.contains("insecure permissions"), "got: {err}");

            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let ep = load_endpoint_from(&path).unwrap();
        assert_eq!(ep.port, 61234);
        assert_eq!(ep.token, "abc-123");
        let _ = fs::remove_dir_all(&dir);
    }
}
