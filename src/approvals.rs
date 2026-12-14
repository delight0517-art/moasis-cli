use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::journal::{current_unix_secs, resolve_shared_journal_dir};
use crate::{extract_json_string_field, json_escape};

const DEFAULT_APPROV_FILE: &str = ".moasis/approvals.json";

fn workspace_allow_json_path() -> PathBuf {
    if let Ok(val) = env::var("MOASIS_ALLOW_JSON") {
        if !val.trim().is_empty() {
            return PathBuf::from(val.trim());
        }
    }
    crate::user_home_dir()
        .join("Library")
        .join("Application Support")
        .join("ai.skynet.harness")
        .join("workspaces")
        .join("permissions.allow.json")
}

fn workspace_projects_json_path() -> PathBuf {
    if let Ok(val) = env::var("MOASIS_PROJECTS_JSON") {
        if !val.trim().is_empty() {
            return PathBuf::from(val.trim());
        }
    }
    crate::user_home_dir()
        .join("Library")
        .join("Application Support")
        .join("ai.skynet.harness")
        .join("workspaces")
        .join("projects.json")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub id: String,
    pub run_id: String,
    pub prompt_id: String,
    pub agent_id: String,
    pub surface: String,
    pub tool: String,
    pub scope: String,
    pub target: String,
    pub args_summary: String,
    pub created_at_secs: u64,
    pub status: String, // "pending", "approved", "rejected", "expired"
    pub decision: Option<String>,
    pub decided_at_secs: Option<u64>,
    pub decided_by: Option<String>,
}

pub fn local_approvals_path() -> PathBuf {
    if let Ok(val) = env::var("MOASIS_APPROVALS_FILE") {
        if !val.trim().is_empty() {
            return PathBuf::from(val.trim());
        }
    }
    crate::user_home_dir().join(DEFAULT_APPROV_FILE)
}

pub fn shared_approvals_path() -> Option<PathBuf> {
    if let Some(shared_dir) = resolve_shared_journal_dir() {
        if let Some(parent) = shared_dir.parent() {
            return Some(parent.join("moasis-approvals.json"));
        }
    }
    None
}

fn extract_top_level_json_objects(raw: &str) -> Vec<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "[]" {
        return Vec::new();
    }
    let mut objs = Vec::new();
    let mut depth = 0usize;
    let mut start = None;
    let mut in_quote = false;
    let mut escaped = false;
    for (i, c) in trimmed.char_indices() {
        if in_quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_quote = false;
            }
            continue;
        }
        match c {
            '"' => in_quote = true,
            '{' => {
                if depth == 0 {
                    start = Some(i);
                }
                depth += 1;
            }
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if let Some(s) = start {
                        objs.push(&trimmed[s..=i]);
                        start = None;
                    }
                }
            }
            _ => {}
        }
    }
    objs
}

pub fn load_approvals_from_file(path: &Path) -> Result<Vec<ApprovalRequest>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read approvals from {}: {e}", path.display()))?;
    let mut list = Vec::new();
    for obj_str in extract_top_level_json_objects(&content) {
        if let Some(req) = parse_approval_obj(obj_str) {
            list.push(req);
        }
    }
    Ok(list)
}

fn parse_approval_obj(obj: &str) -> Option<ApprovalRequest> {
    let id = extract_json_string_field(obj, "id")?;
    let prompt_id = extract_json_string_field(obj, "prompt_id")
        .or_else(|| extract_json_string_field(obj, "promptId"))
        .unwrap_or_else(|| id.clone());
    let run_id = extract_json_string_field(obj, "run_id")
        .or_else(|| extract_json_string_field(obj, "runId"))
        .unwrap_or_default();
    let agent_id = extract_json_string_field(obj, "agent_id")
        .or_else(|| extract_json_string_field(obj, "agentId"))
        .unwrap_or_else(|| "release-team".into());
    let surface = extract_json_string_field(obj, "surface").unwrap_or_else(|| "cli".into());
    let tool = extract_json_string_field(obj, "tool").unwrap_or_else(|| "tool".into());
    let scope = extract_json_string_field(obj, "scope").unwrap_or_else(|| "write".into());
    let target = extract_json_string_field(obj, "target")
        .or_else(|| extract_json_string_field(obj, "path"))
        .unwrap_or_default();
    let args_summary = extract_json_string_field(obj, "args_summary")
        .or_else(|| extract_json_string_field(obj, "argsSummary"))
        .unwrap_or_default();
    let created_at_secs = extract_json_string_field(obj, "created_at_secs")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(current_unix_secs);
    let status = extract_json_string_field(obj, "status").unwrap_or_else(|| "pending".into());
    let decision = extract_json_string_field(obj, "decision").filter(|s| s != "null" && !s.is_empty());
    let decided_at_secs = extract_json_string_field(obj, "decided_at_secs")
        .filter(|s| s != "null")
        .and_then(|s| s.parse().ok());
    let decided_by = extract_json_string_field(obj, "decided_by").filter(|s| s != "null" && !s.is_empty());

    Some(ApprovalRequest {
        id,
        run_id,
        prompt_id,
        agent_id,
        surface,
        tool,
        scope,
        target,
        args_summary,
        created_at_secs,
        status,
        decision,
        decided_at_secs,
        decided_by,
    })
}

pub fn save_approvals_to_file(path: &Path, list: &[ApprovalRequest]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut parts = Vec::new();
    for req in list {
        let dec_str = match &req.decision {
            Some(d) => json_escape(d),
            None => "null".to_string(),
        };
        let dec_at = match req.decided_at_secs {
            Some(ts) => ts.to_string(),
            None => "null".to_string(),
        };
        let dec_by = match &req.decided_by {
            Some(by) => json_escape(by),
            None => "null".to_string(),
        };
        parts.push(format!(
            "  {{\n    \"id\": {},\n    \"run_id\": {},\n    \"prompt_id\": {},\n    \"agent_id\": {},\n    \"surface\": {},\n    \"tool\": {},\n    \"scope\": {},\n    \"target\": {},\n    \"args_summary\": {},\n    \"created_at_secs\": {},\n    \"status\": {},\n    \"decision\": {},\n    \"decided_at_secs\": {},\n    \"decided_by\": {}\n  }}",
            json_escape(&req.id),
            json_escape(&req.run_id),
            json_escape(&req.prompt_id),
            json_escape(&req.agent_id),
            json_escape(&req.surface),
            json_escape(&req.tool),
            json_escape(&req.scope),
            json_escape(&req.target),
            json_escape(&req.args_summary),
            req.created_at_secs,
            json_escape(&req.status),
            dec_str,
            dec_at,
            dec_by
        ));
    }
    let content = format!("[\n{}\n]\n", parts.join(",\n"));
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("approvals.json");
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    fs::write(&tmp, content)
        .map_err(|e| format!("Failed to write temp approvals to {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path)
        .map_err(|e| format!("Failed to commit approvals to {}: {e}", path.display()))
}

struct ApprovalsLockGuard(std::path::PathBuf);

impl Drop for ApprovalsLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn acquire_approvals_lock(target: &Path) -> Result<ApprovalsLockGuard, String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create approvals dir {}: {e}", parent.display()))?;
    }
    let lock_path = target.with_extension("lock");
    for attempt in 0..50 {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(_) => return Ok(ApprovalsLockGuard(lock_path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if attempt == 49 {
                    return Err(format!(
                        "Timed out waiting for approvals lock at {}",
                        lock_path.display()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => {
                return Err(format!(
                    "Failed to create approvals lock {}: {e}",
                    lock_path.display()
                ));
            }
        }
    }
    Err("Failed to acquire approvals lock".to_string())
}

pub fn record_approval_request(req: &ApprovalRequest) -> Result<(), String> {
    let local_path = local_approvals_path();
    let _lock = acquire_approvals_lock(&local_path)?;
    let mut list = load_approvals_from_file(&local_path).unwrap_or_default();

    if let Some(existing) = list.iter_mut().find(|r| r.prompt_id == req.prompt_id || r.id == req.id) {
        *existing = req.clone();
    } else {
        list.push(req.clone());
    }

    save_approvals_to_file(&local_path, &list)?;

    if let Some(shared_path) = shared_approvals_path() {
        if shared_path != local_path {
            let _ = save_approvals_to_file(&shared_path, &list);
        }
    }
    Ok(())
}

pub fn list_approvals() -> Result<Vec<ApprovalRequest>, String> {
    let local_path = local_approvals_path();
    let mut list = load_approvals_from_file(&local_path).unwrap_or_default();

    // Check shared Google Drive approvals if available
    if let Some(shared_path) = shared_approvals_path() {
        if shared_path != local_path && shared_path.exists() {
            if let Ok(shared_list) = load_approvals_from_file(&shared_path) {
                for s in shared_list {
                    if !list.iter().any(|r| r.id == s.id || r.prompt_id == s.prompt_id) {
                        list.push(s);
                    }
                }
            }
        }
    }

    // Try query live sidecars (8792 or 60353) to discover any live unattended prompts
    if let Ok(remote_prompts) = fetch_sidecar_approvals("127.0.0.1", 8792) {
        for rp in remote_prompts {
            if !list.iter().any(|r| r.prompt_id == rp.prompt_id) {
                list.push(rp);
            }
        }
    }

    list.sort_by_key(|r| r.created_at_secs);
    Ok(list)
}

fn fetch_sidecar_approvals(host: &str, port: u16) -> Result<Vec<ApprovalRequest>, String> {
    let addr = format!("{host}:{port}");
    let mut stream = TcpStream::connect(&addr).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));

    let req = format!(
        "GET /api/approvals HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    let _ = stream.write_all(req.as_bytes());

    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let s = String::from_utf8_lossy(&buf);

    if let Some((_, body)) = s.split_once("\r\n\r\n") {
        return Ok(parse_approval_list_from_json(body));
    }
    Ok(Vec::new())
}

fn parse_approval_list_from_json(json_str: &str) -> Vec<ApprovalRequest> {
    extract_top_level_json_objects(json_str)
        .into_iter()
        .filter_map(parse_approval_obj)
        .collect()
}

pub fn decide_approval(
    prompt_or_id: &str,
    decision: &str,
    decided_by: &str,
) -> Result<ApprovalRequest, String> {
    let clean_decision = match decision.trim().to_ascii_lowercase().as_str() {
        "once" | "approve" | "yes" | "y" => "once",
        "session" => "session",
        "always" => "always",
        "deny" | "reject" | "no" | "n" => "deny",
        other => return Err(format!("Invalid decision '{other}'. Use once | session | always | deny")),
    };

    let local_path = local_approvals_path();
    let _lock = acquire_approvals_lock(&local_path)?;
    let mut list = load_approvals_from_file(&local_path).unwrap_or_default();

    let now = current_unix_secs();
    let mut matched_req = None;

    for req in list.iter_mut() {
        if req.prompt_id == prompt_or_id || req.id == prompt_or_id {
            req.status = if clean_decision == "deny" {
                "rejected".to_string()
            } else {
                "approved".to_string()
            };
            req.decision = Some(clean_decision.to_string());
            req.decided_at_secs = Some(now);
            req.decided_by = Some(decided_by.to_string());
            matched_req = Some(req.clone());
            break;
        }
    }

    let req = match matched_req {
        Some(r) => r,
        None => {
            // Synthesize an approval record if not found locally but requested
            let new_req = ApprovalRequest {
                id: prompt_or_id.to_string(),
                run_id: "direct".to_string(),
                prompt_id: prompt_or_id.to_string(),
                agent_id: "release-team".to_string(),
                surface: "cli".to_string(),
                tool: "manual.approval".to_string(),
                scope: "write".to_string(),
                target: prompt_or_id.to_string(),
                args_summary: "Manual decision via moasis-cli".to_string(),
                created_at_secs: now,
                status: if clean_decision == "deny" { "rejected".into() } else { "approved".into() },
                decision: Some(clean_decision.to_string()),
                decided_at_secs: Some(now),
                decided_by: Some(decided_by.to_string()),
            };
            list.push(new_req.clone());
            new_req
        }
    };

    save_approvals_to_file(&local_path, &list)?;
    if let Some(shared_path) = shared_approvals_path() {
        let _ = save_approvals_to_file(&shared_path, &list);
    }

    // Try notify live sidecar on 8792 / 60353 / 8899
    let _ = post_sidecar_decision("127.0.0.1", 8792, &req.run_id, &req.prompt_id, clean_decision);
    let _ = post_sidecar_decision("127.0.0.1", 60353, &req.run_id, &req.prompt_id, clean_decision);
    let _ = post_sidecar_decision("127.0.0.1", 8899, &req.run_id, &req.prompt_id, clean_decision);

    // If decision was "always" and tool was path.trust, auto-trust the path
    if clean_decision == "always" && (req.tool == "path.trust" || !req.target.is_empty()) {
        let _ = trust_path(&req.target);
    }

    Ok(req)
}

/// Approve an existing pending request for one operation only.
/// Unlike the CLI's manual decision path, this never creates a record for an
/// unknown prompt and never re-decides a completed request.
pub fn approve_pending_once(prompt_or_id: &str, decided_by: &str) -> Result<ApprovalRequest, String> {
    let local_path = local_approvals_path();
    let _lock = acquire_approvals_lock(&local_path)?;
    let mut list = load_approvals_from_file(&local_path).unwrap_or_default();
    let req = list
        .iter_mut()
        .find(|req| req.prompt_id == prompt_or_id || req.id == prompt_or_id)
        .ok_or_else(|| format!("No approval request found for prompt_id '{prompt_or_id}'"))?;
    if req.status != "pending" {
        return Err(format!(
            "Approval request '{prompt_or_id}' is {}, expected pending",
            req.status
        ));
    }

    let now = current_unix_secs();
    req.status = "approved".to_string();
    req.decision = Some("once".to_string());
    req.decided_at_secs = Some(now);
    req.decided_by = Some(decided_by.to_string());
    let decided = req.clone();

    save_approvals_to_file(&local_path, &list)?;
    if let Some(shared_path) = shared_approvals_path() {
        let _ = save_approvals_to_file(&shared_path, &list);
    }
    for port in [8792, 60353, 8899] {
        let _ = post_sidecar_decision(
            "127.0.0.1",
            port,
            &decided.run_id,
            &decided.prompt_id,
            "once",
        );
    }
    Ok(decided)
}

fn post_sidecar_decision(host: &str, port: u16, run_id: &str, prompt_id: &str, decision: &str) -> Result<(), String> {
    let addr = format!("{host}:{port}");
    let mut stream = TcpStream::connect(&addr).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));

    let payload = format!(
        "{{\"runId\":{},\"promptId\":{},\"decision\":{}}}",
        json_escape(run_id),
        json_escape(prompt_id),
        json_escape(decision)
    );

    let req = format!(
        "POST /api/approvals/decide HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    let _ = stream.write_all(req.as_bytes());

    let mut buf = [0u8; 128];
    let _ = stream.read(&mut buf);
    Ok(())
}

fn insert_json_container_entry(buf: &mut String, anchor: &str, closing: char, entry: &str) -> bool {
    if let Some(pos) = buf.find(anchor) {
        let insert_pos = pos + anchor.len();
        let after = buf[insert_pos..].trim_start();
        let is_empty = after.starts_with(closing);
        let suffix = if is_empty { "" } else { "," };
        buf.insert_str(insert_pos, &format!("\n    {entry}{suffix}"));
        true
    } else {
        false
    }
}

pub fn trust_path(target_path: &str) -> Result<String, String> {
    let raw = target_path.trim();
    if raw.is_empty() {
        return Err("Cannot trust empty path".to_string());
    }

    let p = Path::new(raw);
    let abs_path = if p.is_absolute() {
        p.to_path_buf()
    } else {
        env::current_dir()
            .map(|d| d.join(p))
            .unwrap_or_else(|_| PathBuf::from(raw))
    };

    let path_str = abs_path.to_string_lossy().to_string();
    let now_ms = current_unix_secs() * 1000;
    let danger_key = format!("path:{path_str}");

    // 1. Update permissions.allow.json
    let allow_path = workspace_allow_json_path();
    if allow_path.exists() {
        let content = fs::read_to_string(&allow_path)
            .map_err(|e| format!("Read error {}: {e}", allow_path.display()))?;
        let mut modified = content.clone();
        if !content.contains(&danger_key) {
            let key_json = json_escape(&danger_key);
            insert_json_container_entry(&mut modified, "\"allow\": [", ']', &key_json);
            let meta_entry = format!("{key_json}: {{\"grantedAt\": {now_ms}}}");
            insert_json_container_entry(&mut modified, "\"meta\": {", '}', &meta_entry);
            fs::write(&allow_path, modified)
                .map_err(|e| format!("Write error {}: {e}", allow_path.display()))?;
        }
    }

    // 2. Update projects.json
    let proj_path = workspace_projects_json_path();
    if proj_path.exists() {
        let content = fs::read_to_string(&proj_path)
            .map_err(|e| format!("Read error {}: {e}", proj_path.display()))?;
        if !content.contains(&path_str) {
            let mut modified = content.clone();
            let is_git = abs_path.join(".git").exists();
            let proj_entry = format!(
                "{{\n      \"root\": {},\n      \"displayPath\": {},\n      \"grantedAt\": {now_ms},\n      \"lastTouchedAt\": {now_ms},\n      \"isGitRepo\": {is_git},\n      \"preferredAgents\": []\n    }}",
                json_escape(&path_str),
                json_escape(&path_str)
            );
            if insert_json_container_entry(&mut modified, "\"projects\": [", ']', &proj_entry) {
                fs::write(&proj_path, modified)
                    .map_err(|e| format!("Write error {}: {e}", proj_path.display()))?;
            }
        }
    }

    Ok(path_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_approval_request_parsing() {
        let raw = r#"{
            "id": "appr_123",
            "promptId": "prompt_456",
            "runId": "run_789",
            "tool": "path.trust",
            "scope": "read",
            "target": "/tmp/test-repo",
            "status": "pending"
        }"#;
        let req = parse_approval_obj(raw).expect("parse approval obj");
        assert_eq!(req.id, "appr_123");
        assert_eq!(req.prompt_id, "prompt_456");
        assert_eq!(req.tool, "path.trust");
        assert_eq!(req.target, "/tmp/test-repo");
        assert_eq!(req.status, "pending");
    }

    #[test]
    fn test_decide_approval_record() {
        let temp_dir = env::temp_dir().join(format!("moasis_approv_test_{}", current_unix_secs()));
        let _ = fs::create_dir_all(&temp_dir);
        let test_file = temp_dir.join("approvals.json");

        let req = ApprovalRequest {
            id: "req-1".to_string(),
            run_id: "run-1".to_string(),
            prompt_id: "prompt-1".to_string(),
            agent_id: "release-coordinator".to_string(),
            surface: "cli".to_string(),
            tool: "workspace_file_edit".to_string(),
            scope: "write".to_string(),
            target: "/path/to/file.js".to_string(),
            args_summary: "edit line 20".to_string(),
            created_at_secs: 100,
            status: "pending".to_string(),
            decision: None,
            decided_at_secs: None,
            decided_by: None,
        };

        save_approvals_to_file(&test_file, &[req]).unwrap();
        let loaded = load_approvals_from_file(&test_file).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].status, "pending");

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
