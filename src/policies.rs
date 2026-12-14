use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct AgentPolicy {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub default_enabled: bool,
    pub skill_markdown: &'static str,
    pub agents_md_block: &'static str,
}

pub const BUILTIN_POLICIES: &[AgentPolicy] = &[
    AgentPolicy {
        id: "auto-slice-chain",
        name: "Auto Slice Chain (새 채팅 자동 이어달리기)",
        description: "승인된 다단계 플랜의 한 슬라이스가 끝나면 확인 질문 없이 ConversationService/CreateConversation으로 다음 슬라이스를 새 대화에서 자동 실행합니다.",
        default_enabled: true,
        skill_markdown: r#"---
name: auto-slice-chain
description: Automatically chain approved multi-step/slice plans across fresh Antigravity conversations using ConversationService/CreateConversation, so completed slices immediately trigger the next slice without stopping to ask for confirmation.
---

# Auto Slice Chain

When executing an approved multi-step plan or roadmap where remaining steps are already confirmed:
1. Complete & verify the current slice (tests/checks pass).
2. Do NOT stop and ask "Should I proceed to the next slice?".
3. Spawn the next slice in a fresh conversation via `ConversationService/CreateConversation` with a compact handoff prompt.
4. Only stop chaining when all approved slices are complete or a hard blocker is hit.
"#,
        agents_md_block: r#"## Auto Slice Chain
When executing an approved multi-step plan or roadmap where remaining steps are already confirmed, do not stop after a single slice to ask for confirmation. Complete and verify the current slice, then automatically spawn the next slice in a fresh conversation via `ConversationService/CreateConversation` until all approved slices are complete or a hard blocker is hit."#,
    },
];

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn state_file_path() -> PathBuf {
    home_dir().join(".moasis").join("agent-policies.json")
}

pub fn load_policy_states() -> Vec<(AgentPolicy, bool)> {
    let path = state_file_path();
    let raw = fs::read_to_string(&path).unwrap_or_default();
    BUILTIN_POLICIES
        .iter()
        .map(|p| {
            let key = format!("\"{}\":", p.id);
            let enabled = if let Some(idx) = raw.find(&key) {
                let rest = raw[idx + key.len()..].trim_start();
                if rest.starts_with("true") {
                    true
                } else if rest.starts_with("false") {
                    false
                } else {
                    p.default_enabled
                }
            } else {
                p.default_enabled
            };
            (p.clone(), enabled)
        })
        .collect()
}

pub fn save_policy_states(states: &[(AgentPolicy, bool)]) -> Result<(), String> {
    let path = state_file_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create ~/.moasis: {e}"))?;
    }
    let mut json = String::from("{\n");
    for (i, (p, enabled)) in states.iter().enumerate() {
        let comma = if i + 1 < states.len() { "," } else { "" };
        json.push_str(&format!("  \"{}\": {}{}\n", p.id, enabled, comma));
    }
    json.push_str("}\n");
    fs::write(&path, json).map_err(|e| format!("Failed to write {}: {e}", path.display()))
}

pub fn apply_policies_to_agents() -> Result<String, String> {
    let states = load_policy_states();
    let home = home_dir();
    let mut report = Vec::new();

    for (policy, enabled) in &states {
        let skill_dir = home.join(".gemini").join("config").join("skills").join(policy.id);
        let skill_file = skill_dir.join("SKILL.md");

        if *enabled {
            fs::create_dir_all(&skill_dir).map_err(|e| format!("mkdir {}: {e}", skill_dir.display()))?;
            fs::write(&skill_file, policy.skill_markdown).map_err(|e| format!("write {}: {e}", skill_file.display()))?;
            sync_agents_md_block(&home.join(".codex").join("AGENTS.md"), policy, true)?;
            report.push(format!("ENABLED  {} -> {}", policy.id, skill_file.display()));
        } else {
            if skill_file.exists() {
                let _ = fs::remove_file(&skill_file);
            }
            let _ = fs::remove_dir(&skill_dir);
            sync_agents_md_block(&home.join(".codex").join("AGENTS.md"), policy, false)?;
            report.push(format!("DISABLED {}", policy.id));
        }
    }
    Ok(report.join("\n"))
}

fn sync_agents_md_block(path: &Path, policy: &AgentPolicy, enabled: bool) -> Result<(), String> {
    let start_marker = format!("<!-- moasis-policy:{} -->", policy.id);
    let end_marker = format!("<!-- /moasis-policy:{} -->", policy.id);
    let existing = fs::read_to_string(path).unwrap_or_default();

    let mut cleaned = existing.clone();
    if let (Some(s), Some(e)) = (cleaned.find(&start_marker), cleaned.find(&end_marker)) {
        let end_idx = e + end_marker.len();
        cleaned.replace_range(s..end_idx, "");
        cleaned = cleaned.trim_end().to_string();
    }

    if enabled {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let mut next = cleaned;
        if !next.is_empty() {
            next.push_str("\n\n");
        }
        next.push_str(&format!("{start_marker}\n{}\n{end_marker}\n", policy.agents_md_block));
        fs::write(path, next).map_err(|e| format!("write {}: {e}", path.display()))?;
    } else if path.exists() {
        fs::write(path, format!("{}\n", cleaned.trim_end())).map_err(|e| format!("write {}: {e}", path.display()))?;
    }
    Ok(())
}

pub fn set_policy_enabled(id: &str, enabled: bool) -> Result<String, String> {
    let mut states = load_policy_states();
    let mut found = false;
    for (p, state) in &mut states {
        if p.id == id {
            *state = enabled;
            found = true;
        }
    }
    if !found {
        return Err(format!("Unknown policy id: {id}"));
    }
    save_policy_states(&states)?;
    apply_policies_to_agents()
}

pub fn run_policies_cli(args: &[String]) -> Result<(), String> {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("list");
    match sub {
        "list" => {
            for (p, enabled) in load_policy_states() {
                println!("[{}] {} - {}", if enabled { "ON " } else { "OFF" }, p.id, p.name);
            }
            Ok(())
        }
        "install" | "apply" => {
            let out = apply_policies_to_agents()?;
            println!("{out}");
            Ok(())
        }
        "enable" | "on" => {
            let id = args.get(1).ok_or("Usage: moasis policies enable <id>")?;
            println!("{}", set_policy_enabled(id, true)?);
            Ok(())
        }
        "disable" | "off" => {
            let id = args.get(1).ok_or("Usage: moasis policies disable <id>")?;
            println!("{}", set_policy_enabled(id, false)?);
            Ok(())
        }
        "ui" => serve_policies_ui(8910),
        _ => Err("Usage: moasis policies [list|install|apply|enable <id>|disable <id>|ui]".to_string()),
    }
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn build_policies_json() -> String {
    let states = load_policy_states();
    let items: Vec<String> = states
        .iter()
        .map(|(p, enabled)| {
            format!(
                r#"{{"id":"{}","name":"{}","description":"{}","enabled":{}}}"#,
                json_escape(p.id),
                json_escape(p.name),
                json_escape(p.description),
                enabled
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

fn serve_policies_ui(port: u16) -> Result<(), String> {
    let addr = format!("127.0.0.1:{port}");
    let listener = TcpListener::bind(&addr).map_err(|e| format!("Bind {addr} failed: {e}"))?;
    let url = format!("http://{addr}");
    println!("Moasis Agent Policies UX running at {url}");
    let _ = std::process::Command::new("open").arg(&url).spawn();

    for stream in listener.incoming().flatten() {
        handle_ui_connection(stream);
    }
    Ok(())
}

fn handle_ui_connection(mut stream: TcpStream) {
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).unwrap_or(0);
    if n == 0 {
        return;
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let first_line = req.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/");

    if method == "GET" && path == "/api/policies" {
        let body = build_policies_json();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    if method == "POST" && path.starts_with("/api/policies/toggle?") {
        let query = path.trim_start_matches("/api/policies/toggle?");
        let mut id = "";
        let mut enabled = false;
        for kv in query.split('&') {
            if let Some((k, v)) = kv.split_once('=') {
                if k == "id" { id = v; }
                if k == "enabled" { enabled = v == "true"; }
            }
        }
        let body = match set_policy_enabled(id, enabled) {
            Ok(_) => build_policies_json(),
            Err(e) => format!(r#"{{"error":"{}"}}"#, json_escape(&e)),
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    let html = UI_HTML;
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
        html.len(),
        html
    );
    let _ = stream.write_all(resp.as_bytes());
}

const UI_HTML: &str = r#"<!doctype html>
<html lang="ko">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>Moasis AI Agent Policies</title>
<style>
  body { font-family: -apple-system, BlinkMacSystemFont, sans-serif; background: #0f1115; color: #e6edf3; margin: 0; padding: 32px; }
  .wrap { max-width: 720px; margin: 0 auto; }
  h1 { font-size: 22px; margin-bottom: 6px; }
  p.sub { color: #8b949e; margin-top: 0; margin-bottom: 24px; font-size: 14px; }
  .card { background: #161b22; border: 1px solid #30363d; border-radius: 12px; padding: 18px 20px; display: flex; justify-content: space-between; align-items: center; gap: 16px; margin-bottom: 12px; }
  .title { font-weight: 600; font-size: 15px; margin-bottom: 4px; }
  .desc { color: #8b949e; font-size: 13px; line-height: 1.45; }
  .switch { position: relative; display: inline-block; width: 48px; height: 26px; flex-shrink: 0; }
  .switch input { opacity: 0; width: 0; height: 0; }
  .slider { position: absolute; cursor: pointer; inset: 0; background: #30363d; border-radius: 26px; transition: .2s; }
  .slider:before { position: absolute; content: ""; height: 20px; width: 20px; left: 3px; bottom: 3px; background: #fff; border-radius: 50%; transition: .2s; }
  input:checked + .slider { background: #2ea043; }
  input:checked + .slider:before { transform: translateX(22px); }
  .status { font-size: 12px; color: #3fb950; margin-top: 12px; min-height: 18px; }
</style>
</head>
<body>
<div class="wrap">
  <h1>Moasis AI Agent Policies</h1>
  <p class="sub">Moasis 설치 및 실행 시 AI 에이전트(Antigravity, Codex)에 자동 적용할 규칙을 켜고 끌 수 있습니다.</p>
  <div id="list"></div>
  <div class="status" id="status"></div>
</div>
<script>
async function load() {
  const res = await fetch('/api/policies');
  const items = await res.json();
  const list = document.getElementById('list');
  list.innerHTML = items.map(p => `
    <div class="card">
      <div>
        <div class="title">${p.name}</div>
        <div class="desc">${p.description}</div>
      </div>
      <label class="switch">
        <input type="checkbox" ${p.enabled ? 'checked' : ''} onchange="toggle('${p.id}', this.checked)" />
        <span class="slider"></span>
      </label>
    </div>
  `).join('');
}
async function toggle(id, enabled) {
  const st = document.getElementById('status');
  st.textContent = '적용 중...';
  await fetch(`/api/policies/toggle?id=${encodeURIComponent(id)}&enabled=${enabled}`, { method: 'POST' });
  st.textContent = `${id}: ${enabled ? 'ON (AI 에이전트에 적용됨)' : 'OFF (비활성화됨)'}`;
}
load();
</script>
</body>
</html>
"#;
