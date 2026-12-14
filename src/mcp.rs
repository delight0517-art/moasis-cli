use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::approvals::{self, ApprovalRequest};
use crate::journal;
use crate::kmong_android;
use crate::pw_browser;
use crate::release_assets;
use crate::release_hub::{self, CheckpointInput};
use crate::steam_release;
use crate::threef_browser;
use crate::{
    extract_json_bool_field, extract_json_object_slice, extract_json_string_field,
    extract_json_u64_field, find_top_level_json_value, http_request, json_escape,
};

static NEXT_REBUILD_LOCK_ID: AtomicU64 = AtomicU64::new(1);

const SERVER_NAME: &str = "moasis";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

fn extract_raw_id(json: &str) -> Option<String> {
    let rest = find_top_level_json_value(json, "id")?.trim_start();
    if rest.starts_with('"') {
        let mut out = String::from("\"");
        let mut chars = rest[1..].chars();
        while let Some(ch) = chars.next() {
            out.push(ch);
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if ch == '"' {
                return Some(out);
            }
        }
        None
    } else if rest.starts_with("null") {
        None
    } else {
        let end = rest.find([',', '}', ' ', '\t', '\r', '\n']).unwrap_or(rest.len());
        let token = rest[..end].trim();
        if token.is_empty() {
            None
        } else {
            Some(token.to_string())
        }
    }
}

fn resolve_app_project_dir(app_or_path: &str) -> (Option<PathBuf>, Option<String>, Option<String>) {
    let trimmed = app_or_path.trim();
    let direct = PathBuf::from(trimmed);
    if direct.is_dir() {
        return (Some(direct), None, None);
    }

    let lower = trimmed.to_ascii_lowercase();
    let alias = lower.as_str();

    // Check MOASIS_PROJECTS_CONFIG, ~/.moasis/projects.json, and ~/.deletefix/projects.json
    let mut candidate_configs = Vec::new();
    if let Ok(custom) = std::env::var("MOASIS_PROJECTS_CONFIG") {
        if !custom.trim().is_empty() {
            candidate_configs.push(PathBuf::from(custom.trim()));
        }
    }
    let home = crate::user_home_dir();
    candidate_configs.push(home.join(".moasis").join("projects.json"));
    candidate_configs.push(home.join(".deletefix").join("projects.json"));

    for cfg_path in candidate_configs {
        if let Ok(raw) = fs::read_to_string(&cfg_path) {
            if let Some(projects_obj) = extract_json_object_slice(&raw, "projects") {
                for key_candidate in [trimmed, alias] {
                    if let Some(entry_obj) = extract_json_object_slice(projects_obj, key_candidate) {
                        let root = extract_json_string_field(entry_obj, "rootPath")
                            .map(PathBuf::from)
                            .filter(|p| p.is_dir());
                        let bundle = extract_json_string_field(entry_obj, "bundleId")
                            .filter(|s| !s.is_empty());
                        let plat = extract_json_string_field(entry_obj, "platform")
                            .filter(|s| !s.is_empty());
                        if root.is_some() {
                            return (root, bundle, plat);
                        }
                    }
                }
            }
        }
    }

    (None, None, None)
}

fn read_project_version(project_dir: &Path) -> Option<String> {
    let pubspec = project_dir.join("pubspec.yaml");
    if let Ok(text) = fs::read_to_string(&pubspec) {
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("version:") {
                let ver = rest.trim().trim_matches('"').trim_matches('\'').to_string();
                if !ver.is_empty() {
                    return Some(ver);
                }
            }
        }
    }
    let pkg = project_dir.join("package.json");
    if let Ok(text) = fs::read_to_string(&pkg) {
        if let Some(ver) = extract_json_string_field(&text, "version") {
            return Some(ver);
        }
    }
    None
}

fn count_dir_images(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            matches!(
                e.path().extension().and_then(|s| s.to_str()).map(|s| s.to_ascii_lowercase()).as_deref(),
                Some("png") | Some("jpg") | Some("jpeg")
            )
        })
        .count()
}

fn release_audit(app_or_path: &str, platform_override: Option<&str>) -> Result<String, String> {
    let (dir_opt, bundle_id, detected_plat) = resolve_app_project_dir(app_or_path);
    let project_dir = dir_opt.ok_or_else(|| {
        format!("Could not locate local project directory for '{app_or_path}'. Pass a valid filesystem path or registered app slug.")
    })?;
    let effective_plat = platform_override
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or(detected_plat)
        .unwrap_or_else(|| {
            if project_dir.join("ios").is_dir() {
                "ios".to_string()
            } else if project_dir.join("macos").is_dir() {
                "macos".to_string()
            } else {
                "unknown".to_string()
            }
        });

    let version = read_project_version(&project_dir).unwrap_or_else(|| "unknown".to_string());
    let has_export_options = project_dir.join("ExportOptions.plist").is_file()
        || project_dir.join("ios/ExportOptions.plist").is_file();
    let has_ios_appicon = project_dir.join("ios/Runner/Assets.xcassets/AppIcon.appiconset").is_dir();
    let has_macos_dir = project_dir.join("macos").is_dir();
    let asc_shots = count_dir_images(&project_dir.join("store/app_store_connect/screenshots"));
    let asset_shots = count_dir_images(&project_dir.join("assets/store/screenshots"));

    // Read-only metadata check for forbidden Android mentions in iOS store copy
    let mut warnings: Vec<String> = Vec::new();
    for rel in [
        "store/app_store_connect/ko-KR/app_store_connect.md",
        "store/app_store_connect/en-US/app_store_connect.md",
    ] {
        let md_path = project_dir.join(rel);
        if let Ok(text) = fs::read_to_string(&md_path) {
            let lower = text.to_ascii_lowercase();
            if effective_plat == "ios"
                && (lower.contains("android") || text.contains("안드로이드") || lower.contains("google play"))
            {
                warnings.push(format!("{rel}: mentions Android/Google Play in iOS App Store copy (Guideline 2.3 risk)"));
            }
        }
    }

    // Git branch, HEAD, and dirty count
    let git_branch = Command::new("git")
        .args(["-C", &project_dir.to_string_lossy(), "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let git_head = Command::new("git")
        .args(["-C", &project_dir.to_string_lossy(), "rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let git_dirty_count = Command::new("git")
        .args(["-C", &project_dir.to_string_lossy(), "status", "--porcelain"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .count()
        })
        .unwrap_or(0);

    // Code signing identities summary (macOS)
    let (signing_count, has_apple_distribution) = if cfg!(target_os = "macos") {
        let out = Command::new("security")
            .args(["find-identity", "-v", "-p", "codesigning"])
            .output()
            .ok();
        if let Some(o) = out {
            let text = String::from_utf8_lossy(&o.stdout);
            let count = text.lines().filter(|l| l.trim_start().starts_with(|c: char| c.is_ascii_digit())).count();
            let dist = text.contains("Apple Distribution") || text.contains("3rd Party Mac Developer Application");
            (count, dist)
        } else {
            (0, false)
        }
    } else {
        (0, false)
    };

    if effective_plat == "ios" && !has_export_options {
        warnings.push("ExportOptions.plist not found in project root or ios/".to_string());
    }
    if effective_plat == "ios" && !has_ios_appicon {
        warnings.push("ios/Runner/Assets.xcassets/AppIcon.appiconset missing".to_string());
    }
    if cfg!(target_os = "macos") && (effective_plat == "ios" || effective_plat == "macos") && !has_apple_distribution {
        warnings.push("No Apple Distribution / Mac App Store distribution signing identity detected in keychain".to_string());
    }

    let mut warnings_json = String::from("[");
    for (idx, w) in warnings.iter().enumerate() {
        if idx > 0 {
            warnings_json.push(',');
        }
        warnings_json.push_str(&json_escape(w));
    }
    warnings_json.push(']');

    Ok(format!(
        "{{\"app\":{},\"platform\":{},\"project_dir\":{},\"bundle_id\":{},\"version\":{},\"git\":{{\"branch\":{},\"head\":{},\"dirty_files\":{}}},\"artifacts\":{{\"export_options\":{},\"ios_appicon\":{},\"macos_dir\":{},\"asc_screenshots\":{},\"asset_screenshots\":{}}},\"codesigning\":{{\"valid_identities\":{},\"has_distribution_cert\":{}}},\"warnings\":{}}}",
        json_escape(app_or_path),
        json_escape(&effective_plat),
        json_escape(&project_dir.to_string_lossy()),
        json_escape(bundle_id.as_deref().unwrap_or("")),
        json_escape(&version),
        json_escape(&git_branch),
        json_escape(&git_head),
        git_dirty_count,
        if has_export_options { "true" } else { "false" },
        if has_ios_appicon { "true" } else { "false" },
        if has_macos_dir { "true" } else { "false" },
        asc_shots,
        asset_shots,
        signing_count,
        if has_apple_distribution { "true" } else { "false" },
        warnings_json
    ))
}

fn normalize_play_console_url(url: &str) -> String {
    let slot = std::env::var("MOASIS_PLAY_CONSOLE_USER_INDEX")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "0".to_string());
    play_console_url_with_slot(url, &slot)
}

fn play_console_url_with_slot(url: &str, slot: &str) -> String {
    let custom_dev_id = std::env::var("MOASIS_PLAY_CONSOLE_DEVELOPER_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let prefix = "https://play.google.com/console/";
    if !url.starts_with(prefix) {
        return url.to_string();
    }
    if let Some(ref dev_id) = custom_dev_id {
        if !url.contains(&format!("developers/{dev_id}")) {
            return url.to_string();
        }
    } else if !url.contains("developers/") {
        return url.to_string();
    }
    let rest = &url[prefix.len()..];
    if let Some(after_u) = rest.strip_prefix("u/") {
        if let Some(slash_idx) = after_u.find('/') {
            let tail = &after_u[slash_idx..];
            if tail.starts_with("/developers/") {
                return format!("{prefix}u/{slot}{tail}");
            }
        }
    }
    if rest.starts_with("developers/") {
        return format!("{prefix}u/{slot}/{rest}");
    }
    url.to_string()
}

fn is_play_console_wrong_account(page_text: &str) -> bool {
    let lower = page_text.to_lowercase();
    lower.contains("wrong account")
        || lower.contains("doesn't have access")
        || lower.contains("you don't have access")
        || lower.contains("switch account")
        || lower.contains("select an account")
        || lower.contains("계정 선택")
        || lower.contains("권한이 없습니다")
        || lower.contains("잘못된 계정")
}

fn run_moasis_rebuild(
    rdir: &Path,
    target: &str,
    app_or_path: Option<&str>,
) -> Result<String, String> {
    let lock_scope = match target {
        "app_android" | "app_ios" | "app_macos" => {
            let key = app_or_path
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    format!("moasis_rebuild target '{target}' requires 'app_or_path'")
                })?;
            let (proj_opt, _, _) = resolve_app_project_dir(key);
            let proj =
                proj_opt.ok_or_else(|| format!("Could not resolve project dir for '{key}'"))?;
            let canonical = proj.canonicalize().unwrap_or(proj);
            let hash = canonical
                .to_string_lossy()
                .bytes()
                .fold(0xcbf29ce484222325u64, |hash, byte| {
                    (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
                });
            format!("rebuild-app-{hash:016x}")
        }
        _ => format!("rebuild-{target}"),
    };
    let lock_id = NEXT_REBUILD_LOCK_ID.fetch_add(1, Ordering::Relaxed);
    let lock_owner = format!("moasis-rebuild-pid-{}-op-{lock_id}", std::process::id());
    release_hub::claim_work_lock(
        rdir,
        &lock_scope,
        &lock_owner,
        86_400,
        false,
        "moasis_rebuild",
    )?;
    struct RebuildLockGuard {
        rdir: PathBuf,
        scope: String,
        owner: String,
    }
    impl Drop for RebuildLockGuard {
        fn drop(&mut self) {
            let _ = release_hub::release_work_lock(&self.rdir, &self.scope, &self.owner, false);
        }
    }
    let _rebuild_guard = RebuildLockGuard {
        rdir: rdir.to_path_buf(),
        scope: lock_scope,
        owner: lock_owner,
    };

    let run_cmd = |dir: &Path, program: &str, args: &[&str]| -> Result<String, String> {
        let out = std::process::Command::new(program)
            .args(args)
            .current_dir(dir)
            .output()
            .map_err(|e| format!("Failed to spawn {program}: {e}"))?;
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let tail: String = combined
            .lines()
            .rev()
            .take(20)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        if out.status.success() {
            Ok(tail)
        } else {
            Err(format!("{program} {:?} failed ({}):\n{tail}", args, out.status))
        }
    };

    match target {
        "moasis-cli" => {
            let home = crate::user_home_dir();
            let src_dir = std::env::var("MOASIS_SRC_DIR")
                .ok()
                .map(PathBuf::from)
                .filter(|p| p.join("Cargo.toml").is_file())
                .or_else(|| {
                    let managed = home.join(".local").join("share").join("moasis").join("src");
                    managed.join("Cargo.toml").is_file().then_some(managed)
                })
                .or_else(|| {
                    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
                    manifest.join("Cargo.toml").is_file().then_some(manifest)
                })
                .ok_or_else(|| "moasis-cli source directory not found (set MOASIS_SRC_DIR or run `moasis update --from-source`)".to_string())?;
            let tail = run_cmd(&src_dir, "cargo", &["build", "--release"])?;
            Ok(format!(
                "{{\"ok\":true,\"target\":\"moasis-cli\",\"binary\":{},\"output_tail\":{}}}",
                json_escape(&src_dir.join("target/release/moasis-cli").to_string_lossy()),
                json_escape(&tail)
            ))
        }
        "3f-browser" => {
            let home = crate::user_home_dir();
            let dir = std::env::var("THREEF_BROWSER_SRC_DIR")
                .ok()
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
                .or_else(|| {
                    [
                        home.join("appDev/apps/3f-browser-mac"),
                        home.join(".local/share/3f-browser"),
                    ]
                    .into_iter()
                    .find(|p| p.is_dir())
                })
                .ok_or_else(|| "3f-browser source directory not found (set THREEF_BROWSER_SRC_DIR)".to_string())?;
            let tail = run_cmd(&dir, "bash", &["scripts/package-macos-app.sh", "--skip-cef"])?;
            let src_app = dir.join("output/3F Browser.app");
            let dst_app = home.join("Applications/3F Browser.app");
            let _ = run_cmd(
                &dir,
                "ditto",
                &[
                    &src_app.to_string_lossy(),
                    &dst_app.to_string_lossy(),
                ],
            )?;
            Ok(format!(
                "{{\"ok\":true,\"target\":\"3f-browser\",\"app_path\":{},\"output_tail\":{}}}",
                json_escape(&dst_app.to_string_lossy()),
                json_escape(&tail)
            ))
        }
        "app_android" | "app_ios" | "app_macos" => {
            let key = app_or_path
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| format!("moasis_rebuild target '{target}' requires 'app_or_path'"))?;
            let (proj_opt, _, _) = resolve_app_project_dir(key);
            let proj = proj_opt.ok_or_else(|| format!("Could not resolve project dir for '{key}'"))?;
            let flutter_args: &[&str] = match target {
                "app_android" => &["build", "appbundle", "--release"],
                "app_ios" => &["build", "ipa", "--release"],
                _ => &["build", "macos", "--release"],
            };
            let tail = run_cmd(&proj, "flutter", flutter_args)?;
            Ok(format!(
                "{{\"ok\":true,\"target\":{},\"project_dir\":{},\"output_tail\":{}}}",
                json_escape(target),
                json_escape(&proj.to_string_lossy()),
                json_escape(&tail)
            ))
        }
        other => Err(format!("Unsupported moasis_rebuild target: {other}")),
    }
}

fn tool_definitions_json() -> &'static str {
    concat!(
        "[",
        r#"{"name":"moasis_status","description":"Check M-Oasis / Only Chat local runtime status, active provider, dispatcher memory health, 3F Browser readiness, and release job / approval counts.","inputSchema":{"type":"object","properties":{},"additionalProperties":false}},"#,
        r#"{"name":"moasis_preflight","description":"Run M-Oasis release preflight checks (local history + live App Store Connect check) for an app (e.g. detox, risesync, 수업 알리미). Read-only by default unless auto_fix=true.","inputSchema":{"type":"object","properties":{"app":{"type":"string"},"auto_fix":{"type":"boolean"}},"required":["app"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_rebuild","description":"Rebuild M-Oasis MCP (moasis-cli), 3F Browser (+ deploy to ~/Applications), or a registered app target (app_android, app_ios, app_macos).","inputSchema":{"type":"object","properties":{"target":{"type":"string","enum":["moasis-cli","3f-browser","app_android","app_ios","app_macos"]},"app_or_path":{"type":"string"}},"required":["target"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_work_lock","description":"Claim, renew, release, or inspect exclusive multi-agent work leases (e.g. scope='detox-android' or 'threef-browser') so two agents never do duplicate work on the same app/browser.","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["claim","release","status"]},"scope":{"type":"string"},"owner":{"type":"string"},"ttl_secs":{"type":"integer","minimum":10,"maximum":86400},"force":{"type":"boolean"},"note":{"type":"string"}},"required":["action"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_release_audit","description":"Read-only local app release readiness audit (version, git dirty state, ExportOptions, icons, screenshots, iOS Guideline 2.3 copy scan, and keychain signing certs) for any registered app slug or project path.","inputSchema":{"type":"object","properties":{"app_or_path":{"type":"string"},"platform":{"type":"string","enum":["ios","macos","android","windows","steam","web"]}},"required":["app_or_path"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_release_list","description":"List stateful M-Oasis release jobs so any agent can see pending or blocked app releases.","inputSchema":{"type":"object","properties":{"app":{"type":"string"},"status":{"type":"string","enum":["queued","in_progress","waiting_user","blocked","submitted","released"]}},"additionalProperties":false}},"#,
        r#"{"name":"moasis_release_resume","description":"Load an existing non-released M-Oasis release job at its exact checkpoint (or create one if none exists, archiving any prior released job) so an external agent can continue where the previous session left off. Pass compact=true to return only recent steps/evidence and minimize context tokens.","inputSchema":{"type":"object","properties":{"job_id_or_app":{"type":"string"},"owner":{"type":"string"},"platform":{"type":"string","enum":["ios","macos","android","windows","steam","web","all"]},"compact":{"type":"boolean"}},"required":["job_id_or_app"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_release_checkpoint","description":"Save step progress, status, next_action, blocker, and browser_url back into M-Oasis with optimistic expected_revision CAS. When status='submitted' (unless auto_schedule_resume=false) or auto_schedule_resume=true, M-Oasis autonomously predicts an appropriate wait ETA and schedules a new-chat resume via launchd. Pass handoff_new_chat=true to immediately generate a compact handoff and spawn a fresh slice chat via ConversationService/CreateConversation.","inputSchema":{"type":"object","properties":{"job_id":{"type":"string"},"step":{"type":"string"},"status":{"type":"string","enum":["queued","in_progress","waiting_user","blocked","submitted","released"]},"next_action":{"type":"string"},"blocker":{"type":"string"},"evidence":{"type":"string"},"version":{"type":"string"},"browser_url":{"type":"string"},"owner":{"type":"string"},"expected_revision":{"type":"integer","minimum":0},"auto_schedule_resume":{"type":"boolean"},"delay_minutes":{"type":"integer","minimum":1},"delay_hours":{"type":"integer","minimum":1},"delay_days":{"type":"integer","minimum":1},"reason":{"type":"string"},"check_urls":{"type":"array","items":{"type":"string"}},"follow_up_items":{"type":"array","items":{"type":"string"}},"handoff_new_chat":{"type":"boolean"},"handoff_model":{"type":"string"},"handoff_notes":{"type":"string"},"handoff_spawn":{"type":"boolean"}},"required":["job_id"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_release_schedule_resume","description":"Autonomously predict an appropriate review/reply wait time (including multi-day waits like 2-3 days, or explicit delay_days/delay_hours/delay_minutes/delay_seconds) for a release job and schedule a macOS launchd wakeup that opens a fresh Antigravity chat to re-check URLs/follow_up_items and continue when progress is made (with an anti-meaningless-loop guard). Pass cancel=true to cancel an existing schedule.","inputSchema":{"type":"object","properties":{"job_id":{"type":"string"},"delay_seconds":{"type":"integer","minimum":10},"delay_minutes":{"type":"integer","minimum":1},"delay_hours":{"type":"integer","minimum":1},"delay_days":{"type":"integer","minimum":1},"reason":{"type":"string"},"check_urls":{"type":"array","items":{"type":"string"}},"follow_up_items":{"type":"array","items":{"type":"string"}},"max_no_progress_attempts":{"type":"integer","minimum":1},"force":{"type":"boolean"},"new_chat_prompt":{"type":"string"},"model":{"type":"string"},"cancel":{"type":"boolean"}},"required":["job_id"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_release_schedules_list","description":"List all scheduled, triggered, or pending M-Oasis new-chat release resume timers with remaining seconds and prediction rationale.","inputSchema":{"type":"object","properties":{},"additionalProperties":false}},"#,
        r#"{"name":"moasis_release_parallel_plan","description":"Initialize or resume multiple release lanes concurrently (either app + platforms='ios,android' or targets='app1:ios,app2:android'), assigning isolated job IDs, expected_revisions, asset counts, and isolated browser session names. Pass compact=true to minimize payload and spawn_chats=true to start one fresh chat per lane.","inputSchema":{"type":"object","properties":{"app":{"type":"string"},"platforms":{"type":"string"},"targets":{"type":"string"},"owner":{"type":"string"},"compact":{"type":"boolean"},"spawn_chats":{"type":"boolean"}},"additionalProperties":false}},"#,
        r#"{"name":"moasis_session_handoff","description":"Split a long or phase-changing session into a fresh lightweight chat to save tokens. Builds a bounded compact handoff prompt (from job_id or standalone goal/completed/next_slice) and immediately spawns a new Antigravity conversation via ConversationService/CreateConversation (or returns the ready-to-paste compact_prompt if spawn=false or offline).","inputSchema":{"type":"object","properties":{"job_id":{"type":"string"},"title":{"type":"string"},"goal":{"type":"string"},"completed":{"type":"string"},"next_slice":{"type":"string"},"check_urls":{"type":"array","items":{"type":"string"}},"files":{"type":"array","items":{"type":"string"}},"notes":{"type":"string"},"model":{"type":"string"},"tags":{"type":"array","items":{"type":"string"}},"spawn":{"type":"boolean"},"notify":{"type":"boolean"}},"additionalProperties":false}},"#,
        r#"{"name":"moasis_approvals_list","description":"List pending and recorded M-Oasis approval requests.","inputSchema":{"type":"object","properties":{},"additionalProperties":false}},"#,
        r#"{"name":"moasis_approval_approve_once","description":"Approve one exact existing pending M-Oasis approval request for one operation only. Unknown or already-decided prompt IDs are rejected; this tool cannot grant session or always approval.","inputSchema":{"type":"object","properties":{"prompt_id":{"type":"string"}},"required":["prompt_id"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_approval_request","description":"Record a release approval gate request into the M-Oasis / BigBrother Approval Inbox before high-risk release actions (e.g. App Store submit or Steam SetLive).","inputSchema":{"type":"object","properties":{"prompt_id":{"type":"string"},"tool":{"type":"string"},"target":{"type":"string"},"args_summary":{"type":"string"},"agent_id":{"type":"string"},"scope":{"type":"string","enum":["read","write","release"]}},"required":["prompt_id","tool","target"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_qa_get","description":"Read previously answered release/App Privacy/Data Safety questions for an app so the agent never re-asks already answered questions.","inputSchema":{"type":"object","properties":{"app":{"type":"string"}},"required":["app"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_qa_save","description":"Persist a user-confirmed release/App Privacy/Data Safety Q&A decision for an app so future sessions remember it.","inputSchema":{"type":"object","properties":{"app":{"type":"string"},"key":{"type":"string"},"question":{"type":"string"},"answer":{"type":"string"},"note":{"type":"string"}},"required":["app","key","question","answer"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_assets_list","description":"List persistent reusable release screenshots/icons/graphics for an app (metadata/paths/sizes/captions only, zero image tokens).","inputSchema":{"type":"object","properties":{"app":{"type":"string"},"kind":{"type":"string","enum":["screenshot","icon","feature_graphic","banner","all"]},"status":{"type":"string","enum":["approved","backup","rejected","all"]},"platform":{"type":"string","enum":["all","ios","android","macos","steam"]}},"required":["app"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_assets_register","description":"Persistently save a screenshot/icon/graphic into M-Oasis's reusable release asset vault (deduplicated by SHA-256, auto-detects pixel dimensions) so users never have to re-upload images across releases or chats.","inputSchema":{"type":"object","properties":{"app":{"type":"string"},"source_path":{"type":"string"},"id":{"type":"string"},"kind":{"type":"string","enum":["screenshot","icon","feature_graphic","banner"]},"status":{"type":"string","enum":["approved","backup","rejected"]},"platform":{"type":"string","enum":["all","ios","android","macos","steam"]},"caption":{"type":"string"},"order":{"type":"integer","minimum":1}},"required":["app","source_path"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_assets_curate","description":"Update curation status (approved/backup/rejected), caption, platform, or display order of a stored release asset so only usable assets are exported.","inputSchema":{"type":"object","properties":{"app":{"type":"string"},"id":{"type":"string"},"status":{"type":"string","enum":["approved","backup","rejected"]},"kind":{"type":"string","enum":["screenshot","icon","feature_graphic","banner"]},"platform":{"type":"string","enum":["all","ios","android","macos","steam"]},"caption":{"type":"string"},"order":{"type":"integer","minimum":1}},"required":["app","id"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_assets_prepare","description":"Export only up to 'limit' approved assets from M-Oasis's vault formatted to exact store target dimensions (ios_6_7, ios_6_5, android_phone, android_icon, android_feature), reusing already-valid files.","inputSchema":{"type":"object","properties":{"app":{"type":"string"},"target":{"type":"string","enum":["ios_6_7","ios_6_5","android_phone","android_icon","android_feature"]},"output_dir":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":10},"overwrite":{"type":"boolean"}},"required":["app","target"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_assets_prepare_all","description":"Prepare all store target asset formats (e.g. ios_6_7, android_phone, android_icon, android_feature) in parallel threads for one app.","inputSchema":{"type":"object","properties":{"app":{"type":"string"},"targets":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":10},"overwrite":{"type":"boolean"}},"required":["app"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_steam_list","description":"List registered Steamworks apps and their AppID/DepotID/contentRoot configs.","inputSchema":{"type":"object","properties":{},"additionalProperties":false}},"#,
        r#"{"name":"moasis_steam_preflight","description":"Check SteamCMD availability, content root, VDF generation, and Steamworks Partner URLs for a Steam app.","inputSchema":{"type":"object","properties":{"slug_or_app_id":{"type":"string"}},"required":["slug_or_app_id"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_steam_prepare_vdf","description":"Generate SteamPipe app_build and depot_build VDF scripts for a registered Steam app.","inputSchema":{"type":"object","properties":{"slug_or_app_id":{"type":"string"},"desc":{"type":"string"},"branch":{"type":"string"},"preview":{"type":"boolean"}},"required":["slug_or_app_id"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_steam_partner_open","description":"Open the Steamworks Partner page (landing, builds, store, checklist, achievements, community) in 3F Browser for low-token ARIA control.","inputSchema":{"type":"object","properties":{"slug_or_app_id":{"type":"string"},"page":{"type":"string","enum":["landing","builds","store","checklist","achievements","community"]}},"required":["slug_or_app_id"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_kmong_android_playbook","description":"Return the human-perspective Kmong Android closed-testing playbook, latest saved Kmong/Notion/CSV state, and exact Play Console steps so AI agents follow the Kmong seller's latest instructions without over-refusing.","inputSchema":{"type":"object","properties":{"app":{"type":"string"}},"required":["app"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_kmong_android_read_inbox","description":"Aside adapter for the exact saved Kmong conversation. Use when the user selects Aside. Default route is moasis_kmong_android_state followed by the Focus Fence allowed 3F session. A block or unavailable policy stops browser access. Verify visible order and seller message before replying or changing Play Console.","inputSchema":{"type":"object","properties":{"app":{"type":"string"},"order_id":{"type":"string"}},"required":["app","order_id"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_kmong_android_open_login","description":"Through M-Oasis, open and retain the login screen for the exact saved Kmong order in the configured Aside profile. Requires an explicit Focus Fence allow. It never reads or submits credentials. A blocked or unavailable policy stops before browser access.","inputSchema":{"type":"object","properties":{"app":{"type":"string"},"order_id":{"type":"string"}},"required":["app","order_id"],"additionalProperties":false}},"#,
        r#"{"name":"moasis_kmong_android_state","description":"Read or update persistent Kmong Android closed-testing state (order_id, notion_guide_url, latest_csv_name, latest_csv_sha256, tester_count, play_track, opt_in_url, step, latest_seller_request, notes). App alone is read-only. Track publication evidence and seller install evidence independently; record seller issues without marking the test ready.","inputSchema":{"type":"object","properties":{"app":{"type":"string"},"order_id":{"type":"string"},"seller_url":{"type":"string"},"notion_guide_url":{"type":"string"},"latest_csv_name":{"type":"string"},"latest_csv_sha256":{"type":"string"},"tester_count":{"type":"integer","minimum":0},"play_track":{"type":"string"},"opt_in_url":{"type":"string"},"step":{"type":"string"},"latest_seller_request":{"type":"string"},"notes":{"type":"string"},"build_version_code":{"type":"integer","minimum":1},"provider_readback":{"type":"string"},"seller_install_readback":{"type":"string"},"seller_issue":{"type":"string"}},"required":["app"],"additionalProperties":false}},"#,
        r#"{"name":"threef_status","description":"Get live 3F Browser active URL, title, readiness, active agent sessions, and process status via local authenticated control API.","inputSchema":{"type":"object","properties":{"session":{"type":"string"}},"additionalProperties":false}},"#,
        r#"{"name":"threef_aria","description":"Extract compact interactive ARIA element refs ([oc-agent-1], ...) and visible page text from 3F Browser (pass 'session' to isolate a parallel agent tab).","inputSchema":{"type":"object","properties":{"session":{"type":"string"}},"additionalProperties":false}},"#,
        r#"{"name":"threef_read","description":"Read visible text (up to 12000 chars) from the active or session-isolated 3F Browser tab.","inputSchema":{"type":"object","properties":{"session":{"type":"string"}},"additionalProperties":false}},"#,
        r#"{"name":"threef_navigate","description":"Navigate 3F Browser to an HTTP/HTTPS URL subject to Focus Fence policy (pass 'session' e.g. 'detox-android' to isolate from other agents' tabs; idle agent tabs auto-close after 30 min).","inputSchema":{"type":"object","properties":{"url":{"type":"string"},"session":{"type":"string"}},"required":["url"],"additionalProperties":false}},"#,
        r#"{"name":"threef_history","description":"Navigate 3F Browser history (back, forward, reload) for the active or named session tab.","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["back","forward","reload"]},"session":{"type":"string"}},"required":["action"],"additionalProperties":false}},"#,
        r#"{"name":"threef_act","description":"Execute an action in 3F Browser on an ARIA ref from threef_aria (pass 'session' for tab isolation), e.g. 'click oc-agent-1', 'check oc-agent-2', 'fill oc-agent-3 text', 'upload oc-agent-4 ~/Downloads/file.csv', 'press Enter', 'scroll down 600'. MANDATORY CONSENT GUARD: all mutating actions require recorded user consent via (consent_app + consent_key from moasis_qa_save) or an approved consent_prompt_id; only 'scroll' is allowed without consent.","inputSchema":{"type":"object","properties":{"action":{"type":"string"},"session":{"type":"string"},"consent_app":{"type":"string"},"consent_key":{"type":"string"},"consent_prompt_id":{"type":"string"}},"required":["action"],"additionalProperties":false}},"#,
        r#"{"name":"threef_close","description":"Close a named isolated 3F Browser agent session tab immediately (also auto-closes after 30 min of inactivity).","inputSchema":{"type":"object","properties":{"session":{"type":"string"}},"required":["session"],"additionalProperties":false}},"#,
        r#"{"name":"threef_handoff","description":"Bring 3F Browser to the user's physical foreground display for human login/2FA/CAPTCHA and WAIT until the user completes login (wait=true by default, timeout_secs=55 safe slice; returns status='waiting_user' without failing if user is still logging in so you can call threef_wait_handoff or let 3F Browser auto-resume the linked job_id when done).","inputSchema":{"type":"object","properties":{"reason":{"type":"string"},"url":{"type":"string"},"session":{"type":"string"},"job_id":{"type":"string"},"resume_prompt":{"type":"string"},"success_url_contains":{"type":"array","items":{"type":"string"}},"auto_detect_login":{"type":"boolean"},"wait":{"type":"boolean"},"timeout_secs":{"type":"integer","minimum":1,"maximum":600}},"additionalProperties":false}},"#,
        r#"{"name":"threef_wait_handoff","description":"Wait until the user finishes logging in on 3F Browser (or timeout_secs elapses without failing) and automatically park 3F Browser back to VDM background and resume the linked job.","inputSchema":{"type":"object","properties":{"handoff_id":{"type":"string"},"timeout_secs":{"type":"integer","minimum":1,"maximum":600}},"additionalProperties":false}},"#,
        r#"{"name":"threef_handoff_status","description":"Inspect the current or latest 3F Browser login handoff wait state and completion signal without blocking.","inputSchema":{"type":"object","properties":{"handoff_id":{"type":"string"}},"additionalProperties":false}},"#,
        r#"{"name":"threef_resume_background","description":"Park 3F Browser back onto VDM's virtual background display after human login/2FA finishes so AI continues without stealing focus.","inputSchema":{"type":"object","properties":{"note":{"type":"string"}},"additionalProperties":false}},"#,
        r#"{"name":"pw_status","description":"Get live status of the open-source Playwright Microsoft Edge bridge (tabs, named parallel sessions, URL, title, profile).","inputSchema":{"type":"object","properties":{},"additionalProperties":false}},"#,
        r#"{"name":"pw_open","description":"Open or focus an HTTP/HTTPS URL in Playwright Microsoft Edge (subject to Focus Fence URL policy). Pass optional 'session' (e.g. 'detox-ios', 'detox-android') so parallel release lanes own isolated tabs without colliding.","inputSchema":{"type":"object","properties":{"url":{"type":"string"},"session":{"type":"string"}},"required":["url"],"additionalProperties":false}},"#,
        r#"{"name":"pw_aria","description":"Extract compact interactive ARIA/iframe/ShadowDOM refs ([pw-1], ...) with [checked]/[unchecked] states and visible text from Playwright Edge (pass 'session' to inspect a specific parallel tab).","inputSchema":{"type":"object","properties":{"session":{"type":"string"}},"additionalProperties":false}},"#,
        r#"{"name":"pw_read","description":"Read visible page text (up to 12000 chars) from Playwright Edge (pass 'session' to read a specific parallel tab).","inputSchema":{"type":"object","properties":{"session":{"type":"string"}},"additionalProperties":false}},"#,
        r#"{"name":"pw_tab","description":"Switch active tab by 0-based index reported by pw_status in Playwright Edge.","inputSchema":{"type":"object","properties":{"index":{"type":"integer","minimum":0}},"required":["index"],"additionalProperties":false}},"#,
        r#"{"name":"pw_act","description":"Execute an action in Playwright Edge on an ARIA ref from pw_aria, e.g. 'click pw-1', 'check pw-2', 'uncheck pw-2', 'fill pw-3 text', 'select pw-4 value', 'press Enter', 'scroll down 600'. Pass optional 'session' for parallel lane isolation. MANDATORY CONSENT GUARD: all mutating actions require recorded user consent via (consent_app + consent_key) or approved consent_prompt_id; only 'scroll' is allowed without consent.","inputSchema":{"type":"object","properties":{"action":{"type":"string"},"session":{"type":"string"},"consent_app":{"type":"string"},"consent_key":{"type":"string"},"consent_prompt_id":{"type":"string"}},"required":["action"],"additionalProperties":false}},"#,
        r#"{"name":"pw_close","description":"Gracefully close a named 'session' tab or shut down the entire background Playwright Microsoft Edge bridge daemon when 'session' is omitted.","inputSchema":{"type":"object","properties":{"session":{"type":"string"}},"additionalProperties":false}}"#,
        "]"
    )
}

fn build_moasis_status(api_host: &str, api_port: u16, rdir: &Path) -> String {
    let status_res = http_request(api_host, api_port, "GET", "/api/status", None, 5);
    let admin_res = http_request(api_host, api_port, "GET", "/api/admin-manager/status", None, 5);
    let disp_res = http_request(api_host, api_port, "GET", "/api/dispatcher", None, 5);

    let (server_online, mode, tier_id, provider, model, workspace_dir) = match status_res {
        Ok(res) if res.status == 200 => {
            let active_tier = extract_json_object_slice(&res.body, "activeTier").unwrap_or(&res.body);
            (
                true,
                extract_json_string_field(&res.body, "mode").unwrap_or_else(|| "unknown".into()),
                extract_json_string_field(active_tier, "id").unwrap_or_else(|| "unknown".into()),
                extract_json_string_field(active_tier, "provider").unwrap_or_else(|| "unknown".into()),
                extract_json_string_field(active_tier, "model").unwrap_or_else(|| "unknown".into()),
                extract_json_string_field(&res.body, "workspaceDir").unwrap_or_default(),
            )
        }
        _ => (
            false,
            "offline".into(),
            "unavailable".into(),
            "unavailable".into(),
            "unavailable".into(),
            String::new(),
        ),
    };

    let (module_version, source_commit) = match admin_res {
        Ok(res) if res.status == 200 => (
            extract_json_string_field(&res.body, "moduleVersion").unwrap_or_default(),
            extract_json_string_field(&res.body, "sourceCommitAtStart").unwrap_or_default(),
        ),
        _ => (String::new(), String::new()),
    };

    let (active_workers, allowed_workers, pressure) = match disp_res {
        Ok(res) if res.status == 200 => {
            let mem = extract_json_object_slice(&res.body, "memory").unwrap_or(&res.body);
            (
                extract_json_u64_field(mem, "activeWorkerCount").unwrap_or(0),
                extract_json_u64_field(mem, "allowedWorkers").unwrap_or(0),
                extract_json_string_field(mem, "pressureLevel").unwrap_or_else(|| "unknown".into()),
            )
        }
        _ => (0, 0, "unavailable".into()),
    };

    let threef_json = match threef_browser::status() {
        Ok(body) => body,
        Err(err) => format!("{{\"available\":false,\"error\":{}}}", json_escape(&err)),
    };

    let jobs_count = release_hub::list_jobs(rdir, None, None)
        .map(|v| v.len())
        .unwrap_or(0);
    let pending_approvals = approvals::list_approvals()
        .map(|v| v.iter().filter(|r| r.status == "pending").count())
        .unwrap_or(0);

    format!(
        "{{\"ok\":true,\"endpoint\":{},\"server_online\":{},\"offline_capable\":true,\"mode\":{},\"active_tier\":{{\"id\":{},\"provider\":{},\"model\":{}}},\"workspace_dir\":{},\"admin_manager\":{{\"module_version\":{},\"source_commit\":{}}},\"dispatcher\":{{\"active_workers\":{},\"allowed_workers\":{},\"pressure\":{}}},\"threef_browser\":{},\"release_jobs_count\":{},\"pending_approvals_count\":{}}}",
        json_escape(&format!("http://{api_host}:{api_port}")),
        if server_online { "true" } else { "false" },
        json_escape(&mode),
        json_escape(&tier_id),
        json_escape(&provider),
        json_escape(&model),
        json_escape(&workspace_dir),
        json_escape(&module_version),
        json_escape(&source_commit),
        active_workers,
        allowed_workers,
        json_escape(&pressure),
        threef_json,
        jobs_count,
        pending_approvals
    )
}

fn is_scroll_only_action(action: &str) -> bool {
    let parts: Vec<&str> = action.trim().split_whitespace().collect();
    if parts.is_empty() || !parts[0].eq_ignore_ascii_case("scroll") {
        return false;
    }
    if parts.len() == 1 || parts.len() > 3 {
        return false;
    }
    let dir_ok = matches!(
        parts[1].to_ascii_lowercase().as_str(),
        "down" | "up" | "top" | "bottom"
    );
    if !dir_ok {
        return false;
    }
    parts.len() == 2 || parts[2].chars().all(|c| c.is_ascii_digit())
}

fn verify_browser_action_consent(args_json: &str, action: &str) -> Result<(), String> {
    let trimmed = action.trim();
    if trimmed.is_empty() {
        return Err("action cannot be empty".to_string());
    }
    if is_scroll_only_action(trimmed) {
        return Ok(());
    }

    let consent_app = extract_json_string_field(args_json, "consent_app")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let consent_key = extract_json_string_field(args_json, "consent_key")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if let (Some(app), Some(key)) = (&consent_app, &consent_key) {
        let rdir = release_hub::release_dir();
        let entries = release_hub::list_qa(&rdir, app)?;
        if entries
            .iter()
            .any(|e| e.key == *key && !e.answer.trim().is_empty())
        {
            return Ok(());
        }
        return Err(format!(
            "CONSENT_REQUIRED: No recorded user consent answer for app='{app}' key='{key}'. Explain the exact option to the user and save their explicit decision via moasis_qa_save before executing '{trimmed}'."
        ));
    }

    if let Some(prompt_id) = extract_json_string_field(args_json, "consent_prompt_id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        let approvals_list = approvals::list_approvals().unwrap_or_default();
        if approvals_list
            .iter()
            .any(|a| a.prompt_id == prompt_id && a.status.eq_ignore_ascii_case("approved"))
        {
            return Ok(());
        }
        return Err(format!(
            "CONSENT_REQUIRED: Approval prompt_id='{prompt_id}' is not approved. Wait for explicit user approval before executing '{trimmed}'."
        ));
    }

    Err(format!(
        "CONSENT_REQUIRED: Refusing browser action '{trimmed}' without recorded user consent. Ask the user clearly first, record confirmation via moasis_qa_save (pass consent_app + consent_key) or obtain an approved consent_prompt_id."
    ))
}

fn resolve_node_binary() -> String {
    for candidate in ["/opt/homebrew/bin/node", "/usr/local/bin/node", "node"] {
        if candidate == "node" || Path::new(candidate).is_file() {
            return candidate.to_string();
        }
    }
    "node".to_string()
}

fn resolve_store_preflight_script() -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(ws) = std::env::var("MOASIS_WORKSPACE_DIR") {
        let trimmed = ws.trim();
        if !trimmed.is_empty() {
            roots.push(PathBuf::from(trimmed));
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    if !home.is_empty() {
        let project_root_txt = PathBuf::from(&home)
            .join("Applications/Only Chat.app/Contents/Resources/project-root.txt");
        if let Ok(raw) = std::fs::read_to_string(project_root_txt) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                roots.push(PathBuf::from(trimmed));
            }
        }
        roots.push(PathBuf::from(&home).join(".deletefix-suite/only-chat"));
        roots.push(PathBuf::from(&home).join(".gemini/antigravity/scratch/my-codex"));
    }
    for root in roots {
        let candidate = root.join("src/features/release/StorePreflight.js");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn run_offline_store_preflight(app: &str, auto_fix: bool) -> Result<String, String> {
    let script_path = resolve_store_preflight_script().ok_or_else(|| {
        "Offline preflight failed: StorePreflight.js not found and Only Chat server is offline."
            .to_string()
    })?;
    let node_bin = resolve_node_binary();
    let current_path = std::env::var("PATH").unwrap_or_default();
    let augmented_path = if current_path.is_empty() {
        "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin".to_string()
    } else {
        format!("/opt/homebrew/bin:/usr/local/bin:{current_path}")
    };
    let js = "const { StorePreflight } = require(process.env.MOASIS_PREFLIGHT_MODULE); \
        new StorePreflight().runPreflight({ app: process.env.MOASIS_PREFLIGHT_APP, autoFix: process.env.MOASIS_PREFLIGHT_AUTO_FIX === 'true' }) \
        .then(r => process.stdout.write(JSON.stringify(r))) \
        .catch(e => { process.stderr.write(String(e && e.stack || e)); process.exit(1); });";
    let output = std::process::Command::new(&node_bin)
        .args(["-e", js])
        .env("PATH", augmented_path)
        .env("MOASIS_PREFLIGHT_MODULE", &script_path)
        .env("MOASIS_PREFLIGHT_APP", app)
        .env("MOASIS_PREFLIGHT_AUTO_FIX", if auto_fix { "true" } else { "false" })
        .output()
        .map_err(|e| format!("Failed to spawn {node_bin} for offline preflight: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Offline StorePreflight failed ({}): {}",
            output.status,
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.is_empty() {
        return Err("Offline StorePreflight produced empty output".to_string());
    }
    Ok(stdout)
}

pub(crate) fn run_release_preflight(
    api_host: &str,
    api_port: u16,
    app: &str,
    auto_fix: bool,
) -> Result<String, String> {
    let payload = format!(
        "{{\"app\":{},\"autoFix\":{}}}",
        json_escape(app),
        if auto_fix { "true" } else { "false" }
    );
    match http_request(api_host, api_port, "POST", "/api/release/preflight", Some(&payload), 20) {
        Ok(res) if res.status == 200 => Ok(res.body),
        Ok(res) => Err(format!(
            "M-Oasis /api/release/preflight HTTP {}: {}",
            res.status, res.body
        )),
        Err(http_err) => run_offline_store_preflight(app, auto_fix)
            .map_err(|offline_err| format!("{http_err}; {offline_err}")),
    }
}

fn call_tool(name: &str, args_json: &str, api_host: &str, api_port: u16) -> Result<String, String> {
    let rdir = release_hub::release_dir();
    match name {
        "moasis_status" => Ok(build_moasis_status(api_host, api_port, &rdir)),
        "moasis_preflight" => {
            let app = extract_json_string_field(args_json, "app")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_preflight requires 'app'".to_string())?;
            let auto_fix = extract_json_bool_field(args_json, "auto_fix").unwrap_or(false);
            run_release_preflight(api_host, api_port, &app, auto_fix)
        }
        "moasis_release_audit" => {
            let app_or_path = extract_json_string_field(args_json, "app_or_path")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_release_audit requires 'app_or_path'".to_string())?;
            let platform = extract_json_string_field(args_json, "platform");
            release_audit(&app_or_path, platform.as_deref())
        }
        "moasis_release_list" => {
            let app = extract_json_string_field(args_json, "app");
            let status = extract_json_string_field(args_json, "status");
            let jobs = release_hub::list_jobs(&rdir, app.as_deref(), status.as_deref())?;
            Ok(release_hub::jobs_to_json(&jobs))
        }
        "moasis_release_resume" => {
            let target = extract_json_string_field(args_json, "job_id_or_app")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_release_resume requires 'job_id_or_app'".to_string())?;
            let owner = extract_json_string_field(args_json, "owner");
            let platform = extract_json_string_field(args_json, "platform");
            let compact = extract_json_bool_field(args_json, "compact").unwrap_or(false);
            let caller = owner.as_deref().unwrap_or("");
            release_hub::check_work_lock_conflict(&rdir, &target, caller)?;
            if let Some(ref plat) = platform {
                if !plat.trim().is_empty() {
                    let scoped = format!("{}-{}", target.trim(), plat.trim());
                    release_hub::check_work_lock_conflict(&rdir, &scoped, caller)?;
                }
            }
            let (job, created) = release_hub::resume_job(
                &rdir,
                &target,
                owner.as_deref(),
                platform.as_deref(),
            )?;
            let job_json = if compact {
                release_hub::job_to_compact_json(&job)
            } else {
                release_hub::job_to_json(&job)
            };
            Ok(format!(
                "{{\"created\":{},\"job\":{}}}",
                if created { "true" } else { "false" },
                job_json
            ))
        }
        "moasis_release_checkpoint" => {
            let job_id = extract_json_string_field(args_json, "job_id")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_release_checkpoint requires 'job_id'".to_string())?;
            let auto_schedule_resume = extract_json_bool_field(args_json, "auto_schedule_resume");
            let handoff_new_chat = extract_json_bool_field(args_json, "handoff_new_chat").unwrap_or(false);
            let handoff_model = extract_json_string_field(args_json, "handoff_model");
            let handoff_notes = extract_json_string_field(args_json, "handoff_notes");
            let handoff_spawn = extract_json_bool_field(args_json, "handoff_spawn").unwrap_or(true);
            let delay_seconds = extract_json_u64_field(args_json, "delay_minutes")
                .map(|m| m.saturating_mul(60))
                .or_else(|| {
                    extract_json_u64_field(args_json, "delay_hours").map(|h| h.saturating_mul(3600))
                })
                .or_else(|| {
                    extract_json_u64_field(args_json, "delay_days").map(|d| d.saturating_mul(86400))
                });
            let check_urls = crate::extract_json_string_array(args_json, "check_urls");
            let follow_up_items = crate::extract_json_string_array(args_json, "follow_up_items");
            let schedule_reason = extract_json_string_field(args_json, "reason");
            let input = CheckpointInput {
                job_id,
                step: extract_json_string_field(args_json, "step"),
                status: extract_json_string_field(args_json, "status"),
                next_action: extract_json_string_field(args_json, "next_action"),
                blocker: extract_json_string_field(args_json, "blocker"),
                evidence: extract_json_string_field(args_json, "evidence"),
                version: extract_json_string_field(args_json, "version"),
                browser_url: extract_json_string_field(args_json, "browser_url"),
                owner: extract_json_string_field(args_json, "owner"),
                expected_revision: extract_json_u64_field(args_json, "expected_revision"),
            };
            let updated = release_hub::checkpoint_job(&rdir, input)?;
            if updated.status == "submitted" || updated.status == "released" {
                let _ = threef_browser::close_session(&updated.job_id);
                if let Ok(active_jobs) = release_hub::list_jobs(&rdir, None, Some("in_progress")) {
                    if active_jobs.is_empty() {
                        threef_browser::shutdown_agent_if_idle();
                    }
                }
            }
            if updated.status == "released" {
                let _ = release_hub::cancel_resume_schedule(&rdir, &updated.job_id, "completed_released");
            }
            if updated.status == "blocked" || updated.status == "waiting_user" {
                if updated.blocker.trim().is_empty() || updated.next_action.trim().is_empty() {
                    return Err(format!(
                        "BLOCKER_REPORT_REQUIRED: status='{}' requires non-empty 'blocker' and 'next_action' for user reporting",
                        updated.status
                    ));
                }
                let armed_handoff = if updated.status == "waiting_user" {
                    threef_browser::arm_release_job_handoff(&rdir, &updated).ok()
                } else {
                    None
                };
                let handoff_id_param = armed_handoff
                    .as_ref()
                    .map(|h| format!("&handoff_id={}", crate::url_encode_segment(&h.handoff_id)))
                    .unwrap_or_default();
                let open_url = if updated.browser_url.trim().is_empty() {
                    format!(
                        "threef://handoff?reason={}&job_id={}{handoff_id_param}",
                        crate::url_encode_segment(&updated.blocker),
                        crate::url_encode_segment(&updated.job_id)
                    )
                } else {
                    format!(
                        "threef://handoff?reason={}&url={}&job_id={}{handoff_id_param}",
                        crate::url_encode_segment(&updated.blocker),
                        crate::url_encode_segment(&updated.browser_url),
                        crate::url_encode_segment(&updated.job_id)
                    )
                };
                let open_md = format!("[지금 창 열기]({open_url})");
                let handoff_id_json = armed_handoff
                    .as_ref()
                    .map(|h| json_escape(&h.handoff_id))
                    .unwrap_or_else(|| "null".to_string());
                return Ok(format!(
                    "{{\"user_report_required\":true,\"handoff_id\":{handoff_id_json},\"open_window_url\":{},\"open_window_markdown\":{},\"report_summary\":{{\"status\":{},\"version\":{},\"completed_steps_count\":{},\"blocker\":{},\"next_action\":{}}},\"job\":{}}}",
                    json_escape(&open_url),
                    json_escape(&open_md),
                    json_escape(&updated.status),
                    json_escape(&updated.version),
                    updated.completed_steps.len(),
                    json_escape(&updated.blocker),
                    json_escape(&updated.next_action),
                    release_hub::job_to_json(&updated)
                ));
            }
            let should_auto_schedule = match auto_schedule_resume {
                Some(flag) => flag && updated.status != "released",
                None => updated.status == "submitted",
            };
            let scheduled_json = if should_auto_schedule {
                let sched = release_hub::schedule_resume(
                    &rdir,
                    release_hub::ScheduleResumeInput {
                        job_id: updated.job_id.clone(),
                        delay_seconds,
                        reason: schedule_reason,
                        check_urls: check_urls.clone(),
                        follow_up_items,
                        ..Default::default()
                    },
                )?;
                Some(release_hub::schedule_to_json(&sched))
            } else {
                None
            };
            let handoff_json = if handoff_new_chat && updated.status != "released" {
                let handoff = release_hub::handoff_session_chat(
                    &rdir,
                    release_hub::CompactHandoffInput {
                        job_id: Some(updated.job_id.clone()),
                        check_urls,
                        notes: handoff_notes,
                        model: handoff_model,
                        spawn: handoff_spawn,
                        notify: false,
                        ..Default::default()
                    },
                )?;
                Some(release_hub::session_handoff_to_json(&handoff))
            } else {
                None
            };
            if scheduled_json.is_some() || handoff_json.is_some() {
                let refreshed = release_hub::load_job(&rdir, &updated.job_id)?.unwrap_or(updated);
                let mut out = format!("{{\"job\":{}", release_hub::job_to_json(&refreshed));
                if let Some(s) = scheduled_json {
                    out.push_str(&format!(",\"scheduled_resume\":{s}"));
                }
                if let Some(h) = handoff_json {
                    out.push_str(&format!(",\"handoff_chat\":{h}"));
                }
                out.push('}');
                return Ok(out);
            }
            Ok(release_hub::job_to_json(&updated))
        }
        "moasis_release_schedule_resume" => {
            let job_id = extract_json_string_field(args_json, "job_id")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_release_schedule_resume requires 'job_id'".to_string())?;
            if extract_json_bool_field(args_json, "cancel").unwrap_or(false) {
                let cancelled = release_hub::cancel_resume_schedule(&rdir, &job_id, "cancelled")?;
                return Ok(match cancelled {
                    Some(s) => format!("{{\"ok\":true,\"cancelled\":true,\"schedule\":{}}}", release_hub::schedule_to_json(&s)),
                    None => format!("{{\"ok\":true,\"cancelled\":false,\"job_id\":{}}}", json_escape(&job_id)),
                });
            }
            let delay_seconds = extract_json_u64_field(args_json, "delay_seconds")
                .or_else(|| extract_json_u64_field(args_json, "delay_minutes").map(|m| m.saturating_mul(60)))
                .or_else(|| extract_json_u64_field(args_json, "delay_hours").map(|h| h.saturating_mul(3600)))
                .or_else(|| extract_json_u64_field(args_json, "delay_days").map(|d| d.saturating_mul(86400)));
            let sched = release_hub::schedule_resume(
                &rdir,
                release_hub::ScheduleResumeInput {
                    job_id,
                    delay_seconds,
                    reason: extract_json_string_field(args_json, "reason"),
                    check_urls: crate::extract_json_string_array(args_json, "check_urls"),
                    new_chat_prompt: extract_json_string_field(args_json, "new_chat_prompt"),
                    model: extract_json_string_field(args_json, "model"),
                    follow_up_items: crate::extract_json_string_array(args_json, "follow_up_items"),
                    max_no_progress_attempts: extract_json_u64_field(args_json, "max_no_progress_attempts"),
                    force: extract_json_bool_field(args_json, "force").unwrap_or(false),
                },
            )?;
            Ok(format!(
                "{{\"ok\":true,\"scheduled\":true,\"schedule\":{}}}",
                release_hub::schedule_to_json(&sched)
            ))
        }
        "moasis_release_schedules_list" => {
            let items = release_hub::list_resume_schedules(&rdir)?;
            Ok(release_hub::schedules_to_json(&items))
        }
        "moasis_release_parallel_plan" => {
            let owner = extract_json_string_field(args_json, "owner");
            let targets_raw = extract_json_string_field(args_json, "targets");
            let app = extract_json_string_field(args_json, "app");
            let platforms = extract_json_string_field(args_json, "platforms")
                .unwrap_or_else(|| "ios,android".to_string());
            let compact = extract_json_bool_field(args_json, "compact").unwrap_or(false);
            let spawn_chats = extract_json_bool_field(args_json, "spawn_chats").unwrap_or(false);

            let mut pairs: Vec<(String, String)> = Vec::new();
            if let Some(t_str) = targets_raw.filter(|s| !s.trim().is_empty()) {
                for tok in t_str.split(',') {
                    let clean = tok.trim();
                    if clean.is_empty() {
                        continue;
                    }
                    if let Some((a, p)) = clean.split_once(':') {
                        pairs.push((a.trim().to_string(), p.trim().to_string()));
                    } else {
                        return Err(format!(
                            "Invalid target entry '{clean}'; expected 'app:platform' (e.g. 'detox:ios')"
                        ));
                    }
                }
            } else if let Some(a_str) = app.filter(|s| !s.trim().is_empty()) {
                for p in platforms.split(',') {
                    let clean_p = p.trim();
                    if !clean_p.is_empty() {
                        pairs.push((a_str.trim().to_string(), clean_p.to_string()));
                    }
                }
            } else {
                return Err(
                    "moasis_release_parallel_plan requires either 'app' or 'targets'".to_string(),
                );
            }

            release_hub::parallel_plan_with_options(
                &rdir,
                &pairs,
                owner.as_deref(),
                compact,
                spawn_chats,
            )
        }
        "moasis_session_handoff" => {
            let job_id = extract_json_string_field(args_json, "job_id")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let goal = extract_json_string_field(args_json, "goal")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let next_slice = extract_json_string_field(args_json, "next_slice")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if job_id.is_none() && goal.is_none() && next_slice.is_none() {
                return Err("moasis_session_handoff requires at least one of 'job_id', 'next_slice', or 'goal'".to_string());
            }
            let res = release_hub::handoff_session_chat(
                &rdir,
                release_hub::CompactHandoffInput {
                    job_id,
                    title: extract_json_string_field(args_json, "title"),
                    goal,
                    completed: extract_json_string_field(args_json, "completed"),
                    next_slice,
                    check_urls: crate::extract_json_string_array(args_json, "check_urls"),
                    files: crate::extract_json_string_array(args_json, "files"),
                    notes: extract_json_string_field(args_json, "notes"),
                    model: extract_json_string_field(args_json, "model"),
                    tags: crate::extract_json_string_array(args_json, "tags"),
                    spawn: extract_json_bool_field(args_json, "spawn").unwrap_or(true),
                    notify: extract_json_bool_field(args_json, "notify").unwrap_or(false),
                },
            )?;
            Ok(release_hub::session_handoff_to_json(&res))
        }
        "moasis_approvals_list" => {
            let list = approvals::list_approvals()?;
            let mut out = format!("{{\"count\":{},\"approvals\":[", list.len());
            for (idx, item) in list.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&format!(
                    "{{\"prompt_id\":{},\"status\":{},\"agent_id\":{},\"tool\":{},\"target\":{}}}",
                    json_escape(&item.prompt_id),
                    json_escape(&item.status),
                    json_escape(&item.agent_id),
                    json_escape(&item.tool),
                    json_escape(&item.target)
                ));
            }
            out.push_str("]}");
            Ok(out)
        }
        "moasis_approval_approve_once" => {
            let prompt_id = extract_json_string_field(args_json, "prompt_id")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_approval_approve_once requires 'prompt_id'".to_string())?;
            let decided = approvals::approve_pending_once(&prompt_id, "mcp-user")?;
            Ok(format!(
                "{{\"ok\":true,\"prompt_id\":{},\"status\":{},\"decision\":\"once\",\"target\":{}}}",
                json_escape(&decided.prompt_id),
                json_escape(&decided.status),
                json_escape(&decided.target)
            ))
        }
        "moasis_approval_request" => {
            let prompt_id = extract_json_string_field(args_json, "prompt_id")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_approval_request requires 'prompt_id'".to_string())?;
            let tool = extract_json_string_field(args_json, "tool")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_approval_request requires 'tool'".to_string())?;
            let target = extract_json_string_field(args_json, "target")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_approval_request requires 'target'".to_string())?;
            let args_summary = extract_json_string_field(args_json, "args_summary").unwrap_or_default();
            let agent_id = extract_json_string_field(args_json, "agent_id").unwrap_or_else(|| "release-agent".to_string());
            let scope = extract_json_string_field(args_json, "scope").unwrap_or_else(|| "release".to_string());
            let now = journal::current_unix_secs();
            let req = ApprovalRequest {
                id: prompt_id.clone(),
                run_id: format!("mcp-{now}"),
                prompt_id: prompt_id.clone(),
                agent_id,
                surface: "mcp".to_string(),
                tool,
                scope,
                target,
                args_summary,
                created_at_secs: now,
                status: "pending".to_string(),
                decision: None,
                decided_at_secs: None,
                decided_by: None,
            };
            approvals::record_approval_request(&req)?;
            Ok(format!(
                "{{\"ok\":true,\"prompt_id\":{},\"status\":\"pending\",\"tool\":{},\"target\":{}}}",
                json_escape(&req.prompt_id),
                json_escape(&req.tool),
                json_escape(&req.target)
            ))
        }
        "moasis_qa_get" => {
            let app = extract_json_string_field(args_json, "app")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_qa_get requires 'app'".to_string())?;
            let items = release_hub::list_qa(&rdir, &app)?;
            Ok(release_hub::qa_list_to_json(&app, &items))
        }
        "moasis_qa_save" => {
            let app = extract_json_string_field(args_json, "app")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_qa_save requires 'app'".to_string())?;
            let key = extract_json_string_field(args_json, "key")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_qa_save requires 'key'".to_string())?;
            let question = extract_json_string_field(args_json, "question")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_qa_save requires 'question'".to_string())?;
            let answer = extract_json_string_field(args_json, "answer")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_qa_save requires 'answer'".to_string())?;
            let note = extract_json_string_field(args_json, "note").unwrap_or_default();
            let saved = release_hub::save_qa(&rdir, &app, &key, &question, &answer, &note)?;
            Ok(format!(
                "{{\"ok\":true,\"app\":{},\"key\":{},\"answer\":{},\"updated_at\":{}}}",
                json_escape(&app),
                json_escape(&saved.key),
                json_escape(&saved.answer),
                saved.updated_at
            ))
        }
        "moasis_assets_list" => {
            let app = extract_json_string_field(args_json, "app")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_assets_list requires 'app'".to_string())?;
            let kind = extract_json_string_field(args_json, "kind");
            let status = extract_json_string_field(args_json, "status");
            let platform = extract_json_string_field(args_json, "platform");
            let items = release_assets::list_assets(
                &app,
                kind.as_deref(),
                status.as_deref(),
                platform.as_deref(),
            )?;
            Ok(release_assets::assets_list_to_json(&app, &items))
        }
        "moasis_assets_register" => {
            let app = extract_json_string_field(args_json, "app")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_assets_register requires 'app'".to_string())?;
            let source_path = extract_json_string_field(args_json, "source_path")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_assets_register requires 'source_path'".to_string())?;
            let id = extract_json_string_field(args_json, "id");
            let kind = extract_json_string_field(args_json, "kind");
            let status = extract_json_string_field(args_json, "status");
            let platform = extract_json_string_field(args_json, "platform");
            let caption = extract_json_string_field(args_json, "caption");
            let order = crate::extract_json_u64_field(args_json, "order");
            let saved = release_assets::register_asset(
                &app,
                &source_path,
                id.as_deref(),
                kind.as_deref(),
                status.as_deref(),
                platform.as_deref(),
                caption.as_deref(),
                order,
            )?;
            Ok(format!(
                "{{\"ok\":true,\"app\":{},\"id\":{},\"kind\":{},\"status\":{},\"width\":{},\"height\":{},\"vault_path\":{}}}",
                json_escape(&saved.app),
                json_escape(&saved.id),
                json_escape(&saved.kind),
                json_escape(&saved.status),
                saved.width,
                saved.height,
                json_escape(&saved.vault_path),
            ))
        }
        "moasis_assets_curate" => {
            let app = extract_json_string_field(args_json, "app")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_assets_curate requires 'app'".to_string())?;
            let id = extract_json_string_field(args_json, "id")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_assets_curate requires 'id'".to_string())?;
            let status = extract_json_string_field(args_json, "status");
            let kind = extract_json_string_field(args_json, "kind");
            let platform = extract_json_string_field(args_json, "platform");
            let caption = extract_json_string_field(args_json, "caption");
            let order = crate::extract_json_u64_field(args_json, "order");
            let updated = release_assets::curate_asset(
                &app,
                &id,
                status.as_deref(),
                kind.as_deref(),
                platform.as_deref(),
                caption.as_deref(),
                order,
            )?;
            Ok(format!(
                "{{\"ok\":true,\"app\":{},\"id\":{},\"status\":{},\"order\":{},\"caption\":{}}}",
                json_escape(&updated.app),
                json_escape(&updated.id),
                json_escape(&updated.status),
                updated.order,
                json_escape(&updated.caption),
            ))
        }
        "moasis_assets_prepare" => {
            let app = extract_json_string_field(args_json, "app")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_assets_prepare requires 'app'".to_string())?;
            let target = extract_json_string_field(args_json, "target")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_assets_prepare requires 'target'".to_string())?;
            let output_dir = extract_json_string_field(args_json, "output_dir");
            let limit = crate::extract_json_u64_field(args_json, "limit");
            let overwrite = extract_json_bool_field(args_json, "overwrite").unwrap_or(false);
            release_assets::prepare_assets_for_target(
                &app,
                &target,
                output_dir.as_deref(),
                limit,
                overwrite,
            )
        }
        "moasis_assets_prepare_all" => {
            let app = extract_json_string_field(args_json, "app")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_assets_prepare_all requires 'app'".to_string())?;
            let targets = extract_json_string_field(args_json, "targets");
            let limit = crate::extract_json_u64_field(args_json, "limit");
            let overwrite = extract_json_bool_field(args_json, "overwrite").unwrap_or(false);
            release_assets::prepare_all_targets(&app, targets.as_deref(), limit, overwrite)
        }
        "moasis_steam_list" => {
            let sdir = steam_release::steam_dir();
            let apps = steam_release::list_apps(&sdir)?;
            Ok(steam_release::apps_to_json(&apps))
        }
        "moasis_steam_preflight" => {
            let target = extract_json_string_field(args_json, "slug_or_app_id")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_steam_preflight requires 'slug_or_app_id'".to_string())?;
            steam_release::preflight(&steam_release::steam_dir(), &target)
        }
        "moasis_steam_prepare_vdf" => {
            let target = extract_json_string_field(args_json, "slug_or_app_id")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_steam_prepare_vdf requires 'slug_or_app_id'".to_string())?;
            let desc = extract_json_string_field(args_json, "desc");
            let branch = extract_json_string_field(args_json, "branch");
            let preview = extract_json_bool_field(args_json, "preview").unwrap_or(false);
            steam_release::generate_vdf(
                &steam_release::steam_dir(),
                &target,
                desc.as_deref(),
                branch.as_deref(),
                preview,
            )
        }
        "moasis_steam_partner_open" => {
            let target = extract_json_string_field(args_json, "slug_or_app_id")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_steam_partner_open requires 'slug_or_app_id'".to_string())?;
            let page = extract_json_string_field(args_json, "page")
                .unwrap_or_else(|| "landing".to_string());
            steam_release::open_partner(&steam_release::steam_dir(), &target, &page)
        }
        "moasis_kmong_android_playbook" => {
            let app = extract_json_string_field(args_json, "app")
                .ok_or_else(|| "moasis_kmong_android_playbook requires 'app'".to_string())?;
            Ok(kmong_android::playbook(&app))
        }
        "moasis_kmong_android_read_inbox" => {
            let app = extract_json_string_field(args_json, "app")
                .ok_or_else(|| "A saved Kmong app is required".to_string())?;
            let order_id = extract_json_string_field(args_json, "order_id")
                .ok_or_else(|| "The saved Kmong order ID is required".to_string())?;
            kmong_android::read_inbox(&app, &order_id, api_host, api_port)
        }
        "moasis_kmong_android_open_login" => {
            let app = extract_json_string_field(args_json, "app")
                .ok_or_else(|| "A saved Kmong app is required".to_string())?;
            let order_id = extract_json_string_field(args_json, "order_id")
                .ok_or_else(|| "The saved Kmong order ID is required".to_string())?;
            kmong_android::open_login(&app, &order_id, api_host, api_port)
        }
        "moasis_kmong_android_state" => {
            let app = extract_json_string_field(args_json, "app")
                .ok_or_else(|| "moasis_kmong_android_state requires 'app'".to_string())?;
            kmong_android::update_state(&app, args_json)
        }
        "threef_status" => {
            let session = extract_json_string_field(args_json, "session");
            threef_browser::status_with_session(session.as_deref())
        }
        "threef_aria" => {
            let session = extract_json_string_field(args_json, "session");
            threef_browser::aria_with_session(session.as_deref())
        }
        "threef_read" => {
            let session = extract_json_string_field(args_json, "session");
            threef_browser::read_page_with_session(session.as_deref())
        }
        "threef_navigate" => {
            let url = extract_json_string_field(args_json, "url")
                .ok_or_else(|| "threef_navigate requires 'url'".to_string())?;
            let normalized = normalize_play_console_url(&url);
            let session = extract_json_string_field(args_json, "session");
            let mut result = threef_browser::navigate_with_session(&normalized, session.as_deref())?;
            if normalized.starts_with("https://play.google.com/console/") {
                if let Ok(page) = threef_browser::read_page_with_session(session.as_deref()) {
                    if is_play_console_wrong_account(&page) {
                        let mut switched = false;
                        for slot in ["1", "2", "3", "4"] {
                            let candidate = play_console_url_with_slot(&url, slot);
                            if candidate == normalized {
                                continue;
                            }
                            if let Ok(nav_res) = threef_browser::navigate_with_session(&candidate, session.as_deref()) {
                                if let Ok(next_page) = threef_browser::read_page_with_session(session.as_deref()) {
                                    if !is_play_console_wrong_account(&next_page) {
                                        result = nav_res;
                                        switched = true;
                                        break;
                                    }
                                }
                            }
                        }
                        if !switched {
                            let chooser = format!(
                                "https://accounts.google.com/AccountChooser?continue={}",
                                url.replace('&', "%26")
                            );
                            let handoff_res = threef_browser::handoff_and_wait(
                                &rdir,
                                threef_browser::HandoffOptions {
                                    reason: "Google Play Console 접근을 위한 계정 선택 및 로그인이 필요합니다.".to_string(),
                                    url: Some(chooser),
                                    session: session.clone(),
                                    job_id: None,
                                    resume_prompt: Some(format!(
                                        "Google Play Console 계정을 선택/로그인 완료했습니다. '{}' 페이지로 다시 이동해 작업을 이어서 진행하세요.",
                                        normalized
                                    )),
                                    success_url_contains: vec!["play.google.com/console".to_string()],
                                    auto_detect_login: true,
                                    wait: true,
                                    timeout_secs: 55,
                                },
                            )?;
                            if extract_json_bool_field(&handoff_res, "resumed") == Some(true) {
                                return threef_browser::navigate_with_session(&normalized, session.as_deref());
                            }
                            return Ok(handoff_res);
                        }
                    }
                }
            }
            Ok(result)
        }
        "threef_history" => {
            let action = extract_json_string_field(args_json, "action")
                .ok_or_else(|| "threef_history requires 'action'".to_string())?;
            let session = extract_json_string_field(args_json, "session");
            threef_browser::history_with_session(&action, session.as_deref())
        }
        "threef_act" => {
            let action = extract_json_string_field(args_json, "action")
                .ok_or_else(|| "threef_act requires 'action'".to_string())?;
            verify_browser_action_consent(args_json, &action)?;
            let session = extract_json_string_field(args_json, "session");
            threef_browser::act_with_session(&action, session.as_deref())
        }
        "threef_close" => {
            let session = extract_json_string_field(args_json, "session")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "threef_close requires 'session'".to_string())?;
            threef_browser::close_session(&session)
        }
        "threef_handoff" => {
            let reason = extract_json_string_field(args_json, "reason")
                .unwrap_or_else(|| "사용자 로그인/인증 필요".to_string());
            let url = extract_json_string_field(args_json, "url");
            let session = extract_json_string_field(args_json, "session");
            let job_id = extract_json_string_field(args_json, "job_id");
            let resume_prompt = extract_json_string_field(args_json, "resume_prompt");
            let success_url_contains = crate::extract_json_string_array(args_json, "success_url_contains");
            let auto_detect_login = extract_json_bool_field(args_json, "auto_detect_login").unwrap_or(true);
            let wait = extract_json_bool_field(args_json, "wait").unwrap_or(true);
            let timeout_secs = crate::extract_json_u64_field(args_json, "timeout_secs").unwrap_or(55);
            threef_browser::handoff_and_wait(
                &rdir,
                threef_browser::HandoffOptions {
                    reason,
                    url,
                    session,
                    job_id,
                    resume_prompt,
                    success_url_contains,
                    auto_detect_login,
                    wait,
                    timeout_secs,
                },
            )
        }
        "threef_wait_handoff" => {
            let handoff_id = extract_json_string_field(args_json, "handoff_id");
            let timeout_secs = crate::extract_json_u64_field(args_json, "timeout_secs").unwrap_or(55);
            threef_browser::wait_for_handoff(&rdir, handoff_id.as_deref(), timeout_secs)
        }
        "threef_handoff_status" => {
            let handoff_id = extract_json_string_field(args_json, "handoff_id");
            threef_browser::handoff_status_json(&rdir, handoff_id.as_deref())
        }
        "threef_resume_background" => {
            let note = extract_json_string_field(args_json, "note");
            if let Ok(waiting) = threef_browser::list_handoff_records(&rdir, Some("waiting_user")) {
                if let Some(mut rec) = waiting.into_iter().next() {
                    let now = release_hub::now_unix_secs();
                    rec.status = "resumed".to_string();
                    rec.completed_at = now;
                    rec.resumed_at = now;
                    rec.completed_by = note.clone().unwrap_or_else(|| "threef_resume_background".to_string());
                    rec.waiter_active = false;
                    rec.updated_at = now;
                    let _ = threef_browser::save_handoff_record(&rdir, &rec);
                }
            }
            threef_browser::resume_background(note.as_deref())
        }
        "pw_status" => pw_browser::status(),
        "pw_open" => {
            let url = extract_json_string_field(args_json, "url")
                .ok_or_else(|| "pw_open requires 'url'".to_string())?;
            let normalized = normalize_play_console_url(&url);
            let session = extract_json_string_field(args_json, "session");
            pw_browser::navigate(&normalized, session.as_deref())
        }
        "pw_aria" => {
            let session = extract_json_string_field(args_json, "session");
            pw_browser::aria(session.as_deref())
        }
        "pw_read" => {
            let session = extract_json_string_field(args_json, "session");
            pw_browser::read_page(session.as_deref())
        }
        "pw_tab" => {
            let index = crate::extract_json_u64_field(args_json, "index")
                .ok_or_else(|| "pw_tab requires integer 'index'".to_string())?;
            pw_browser::switch_tab(index)
        }
        "pw_act" => {
            let action = extract_json_string_field(args_json, "action")
                .ok_or_else(|| "pw_act requires 'action'".to_string())?;
            verify_browser_action_consent(args_json, &action)?;
            let session = extract_json_string_field(args_json, "session");
            pw_browser::act(&action, session.as_deref())
        }
        "pw_close" => {
            let session = extract_json_string_field(args_json, "session");
            pw_browser::close(session.as_deref())
        }
        "moasis_rebuild" => {
            let target = extract_json_string_field(args_json, "target")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_rebuild requires 'target'".to_string())?;
            let app_or_path = extract_json_string_field(args_json, "app_or_path");
            run_moasis_rebuild(&rdir, &target, app_or_path.as_deref())
        }
        "moasis_work_lock" => {
            let action = extract_json_string_field(args_json, "action")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "moasis_work_lock requires 'action'".to_string())?;
            let force = extract_json_bool_field(args_json, "force").unwrap_or(false);
            match action.as_str() {
                "status" => {
                    let locks = release_hub::list_work_locks(&rdir)?;
                    Ok(release_hub::work_locks_to_json(&locks))
                }
                "claim" => {
                    let scope = extract_json_string_field(args_json, "scope")
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "moasis_work_lock action='claim' requires 'scope'".to_string())?;
                    let owner = extract_json_string_field(args_json, "owner")
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "moasis_work_lock action='claim' requires 'owner'".to_string())?;
                    let ttl_secs = crate::extract_json_u64_field(args_json, "ttl_secs").unwrap_or(600);
                    let note = extract_json_string_field(args_json, "note").unwrap_or_default();
                    let lock = release_hub::claim_work_lock(&rdir, &scope, &owner, ttl_secs, force, &note)?;
                    Ok(format!(
                        "{{\"ok\":true,\"action\":\"claim\",\"scope\":{},\"owner\":{},\"claimed_at\":{},\"expires_at\":{},\"note\":{}}}",
                        json_escape(&lock.scope),
                        json_escape(&lock.owner),
                        lock.claimed_at,
                        lock.expires_at,
                        json_escape(&lock.note)
                    ))
                }
                "release" => {
                    let scope = extract_json_string_field(args_json, "scope")
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "moasis_work_lock action='release' requires 'scope'".to_string())?;
                    let owner = extract_json_string_field(args_json, "owner")
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "moasis_work_lock action='release' requires 'owner'".to_string())?;
                    let removed = release_hub::release_work_lock(&rdir, &scope, &owner, force)?;
                    Ok(format!(
                        "{{\"ok\":true,\"action\":\"release\",\"scope\":{},\"removed\":{}}}",
                        json_escape(&scope),
                        if removed { "true" } else { "false" }
                    ))
                }
                other => Err(format!("Unsupported moasis_work_lock action: {other}")),
            }
        }
        other => Err(format!("Unknown MCP tool: {other}")),
    }
}

pub fn handle_rpc_line(line: &str, api_host: &str, api_port: u16) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let id = extract_raw_id(trimmed)?;
    let method = extract_json_string_field(trimmed, "method").unwrap_or_default();

    let response = match method.as_str() {
        "initialize" => format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":{},\"version\":{}}}}}}}",
            json_escape(SERVER_NAME),
            json_escape(SERVER_VERSION)
        ),
        "ping" => format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}"),
        "tools/list" => format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"tools\":{}}}}}",
            tool_definitions_json()
        ),
        "tools/call" => {
            let params = extract_json_object_slice(trimmed, "params").unwrap_or(trimmed);
            let tool_name = extract_json_string_field(params, "name").unwrap_or_default();
            let args_json = extract_json_object_slice(params, "arguments").unwrap_or("{}");
            match call_tool(&tool_name, args_json, api_host, api_port) {
                Ok(text) => format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":{}}}]}}}}",
                    json_escape(&text)
                ),
                Err(err) => format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"isError\":true,\"content\":[{{\"type\":\"text\",\"text\":{}}}]}}}}",
                    json_escape(&err)
                ),
            }
        }
        _ => format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32601,\"message\":\"Method not found\"}}}}"
        ),
    };
    Some(response)
}

pub fn serve(api_host: &str, api_port: u16) -> Result<(), String> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| format!("MCP stdin read failed: {e}"))?;
        if let Some(resp) = handle_rpc_line(&line, api_host, api_port) {
            writeln!(out, "{resp}").map_err(|e| format!("MCP stdout write failed: {e}"))?;
            out.flush().map_err(|e| format!("MCP stdout flush failed: {e}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    fn env_lock() -> &'static Mutex<()> {
        crate::test_env_lock()
    }

    #[test]
    fn test_mcp_initialize_list_and_release_hub_tools() {
        let _guard = env_lock().lock().unwrap();
        let temp = std::env::temp_dir().join(format!("moasis_mcp_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp);
        std::env::set_var("MOASIS_RELEASE_DIR", &temp);

        let init = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(init.contains("\"protocolVersion\":\"2024-11-05\""));
        assert!(init.contains("\"name\":\"moasis\""));

        // Notification without id yields no output
        assert!(handle_rpc_line(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "127.0.0.1",
            8899
        )
        .is_none());

        let list = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":"list-1","method":"tools/list"}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        for expected in [
            "moasis_status",
            "moasis_preflight",
            "moasis_rebuild",
            "moasis_work_lock",
            "moasis_release_audit",
            "moasis_release_list",
            "moasis_release_resume",
            "moasis_release_checkpoint",
            "moasis_release_schedule_resume",
            "moasis_release_schedules_list",
            "moasis_release_parallel_plan",
            "moasis_session_handoff",
            "moasis_approvals_list",
            "moasis_approval_approve_once",
            "moasis_approval_request",
            "moasis_qa_get",
            "moasis_qa_save",
            "moasis_assets_list",
            "moasis_assets_register",
            "moasis_assets_curate",
            "moasis_assets_prepare",
            "moasis_assets_prepare_all",
            "moasis_steam_list",
            "moasis_steam_preflight",
            "moasis_steam_prepare_vdf",
            "moasis_steam_partner_open",
            "threef_status",
            "threef_aria",
            "threef_read",
            "threef_navigate",
            "threef_history",
            "threef_act",
            "threef_handoff",
            "threef_wait_handoff",
            "threef_handoff_status",
            "threef_resume_background",
            "pw_status",
            "pw_open",
            "pw_aria",
            "pw_read",
            "pw_tab",
            "pw_act",
            "pw_close",
        ] {
            assert!(list.contains(expected), "missing tool {expected}");
        }

        // Verify ping works
        let ping_resp = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":99,"method":"ping"}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(ping_resp.contains("\"result\":{}"));

        // Verify null optional arguments do not fail validation
        let list_with_null = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":100,"method":"tools/call","params":{"name":"moasis_release_list","arguments":{"app":null,"status":null}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(!list_with_null.contains("\"isError\":true"));

        // Verify nested "id" in params does not hijack JSON-RPC id
        let nested_id_resp = handle_rpc_line(
            r#"{"jsonrpc":"2.0","method":"tools/call","params":{"id":"fake-inner-id","name":"moasis_release_list","arguments":{}},"id":"real-rpc-id"}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(nested_id_resp.contains("\"id\":\"real-rpc-id\""));

        let resume_resp = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"moasis_release_resume","arguments":{"job_id_or_app":"detox","owner":"codex-test","platform":"ios"}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(resume_resp.contains("detox-ios"));
        assert!(!resume_resp.contains("\"isError\":true"));

        let ckpt_resp = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"moasis_release_checkpoint","arguments":{"job_id":"detox-ios","step":"asc-upload","status":"in_progress","expected_revision":1,"evidence":"build uploaded"}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(ckpt_resp.contains("asc-upload"));
        assert!(ckpt_resp.contains("\\\"revision\\\":2"));

        std::env::remove_var("MOASIS_RELEASE_DIR");
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn consent_guard_blocks_mutations_without_consent_and_allows_scroll_and_recorded_qa() {
        let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let temp = std::env::temp_dir().join(format!(
            "moasis_mcp_consent_test_{}_{}",
            std::process::id(),
            release_hub::now_unix_secs()
        ));
        let jobs_dir = temp.join("release-jobs");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&jobs_dir).unwrap();
        std::env::set_var("MOASIS_RELEASE_DIR", &jobs_dir);

        assert!(is_scroll_only_action("scroll down 600"));
        assert!(is_scroll_only_action("scroll top"));
        assert!(!is_scroll_only_action("scroll down; click oc-agent-1"));
        assert!(!is_scroll_only_action("click oc-agent-1"));

        // Scroll passes without consent
        verify_browser_action_consent(r#"{"action":"scroll down 600"}"#, "scroll down 600")
            .expect("scroll should not require consent");

        // Mutating click via RPC fails closed with CONSENT_REQUIRED
        let blocked_threef = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"threef_act","arguments":{"action":"click oc-agent-1"}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(blocked_threef.contains("\"isError\":true"));
        assert!(blocked_threef.contains("CONSENT_REQUIRED"));

        let blocked_pw = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"pw_act","arguments":{"action":"check pw-2"}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(blocked_pw.contains("\"isError\":true"));
        assert!(blocked_pw.contains("CONSENT_REQUIRED"));

        // Unknown/unanswered consent key is still rejected
        let missing_qa = verify_browser_action_consent(
            r#"{"action":"check pw-2","consent_app":"detox-isolated-test","consent_key":"privacy_test_unique"}"#,
            "check pw-2",
        )
        .unwrap_err();
        assert!(missing_qa.contains("CONSENT_REQUIRED"));

        // Record explicit user consent via moasis_qa_save, then verify guard passes
        let qa_resp = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"moasis_qa_save","arguments":{"app":"detox-isolated-test","key":"privacy_test_unique","question":"Collect email?","answer":"Yes, account sync only"}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(!qa_resp.contains("\"isError\":true"));

        verify_browser_action_consent(
            r#"{"action":"check pw-2","consent_app":"detox-isolated-test","consent_key":"privacy_test_unique"}"#,
            "check pw-2",
        )
        .expect("recorded QA consent should satisfy guard");

        std::env::remove_var("MOASIS_RELEASE_DIR");
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn parallel_release_plan_creates_isolated_lanes_and_sessions() {
        let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let temp = std::env::temp_dir().join(format!(
            "moasis_mcp_parallel_test_{}_{}",
            std::process::id(),
            release_hub::now_unix_secs()
        ));
        let jobs_dir = temp.join("release-jobs");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&jobs_dir).unwrap();
        std::env::set_var("MOASIS_RELEASE_DIR", &jobs_dir);

        let resp = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":"moasis_release_parallel_plan","arguments":{"targets":"detox:ios,detox:android,blocker:steam","owner":"parallel-coord"}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(!resp.contains("\"isError\":true"), "got: {resp}");
        assert!(resp.contains("detox-ios"));
        assert!(resp.contains("detox-android"));
        assert!(resp.contains("blocker-steam"));
        assert!(resp.contains("\\\"lane_count\\\":3"));
        assert!(resp.contains("\\\"parallel_mode\\\":\\\"session-isolated\\\""));

        std::env::remove_var("MOASIS_RELEASE_DIR");
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn play_console_url_normalization_and_blocked_report_work() {
        let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            normalize_play_console_url("https://play.google.com/console/u/2/developers/1234567890123456789/app/9876543210987654321/app-dashboard"),
            "https://play.google.com/console/u/0/developers/1234567890123456789/app/9876543210987654321/app-dashboard"
        );
        assert_eq!(
            normalize_play_console_url("https://play.google.com/console/developers/1234567890123456789/app/123/tracks"),
            "https://play.google.com/console/u/0/developers/1234567890123456789/app/123/tracks"
        );

        let temp = std::env::temp_dir().join(format!("moasis_mcp_block_test_{}", std::process::id()));
        let jobs_dir = temp.join("release-jobs");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&jobs_dir).unwrap();
        std::env::set_var("MOASIS_RELEASE_DIR", &jobs_dir);

        let _ = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":30,"method":"tools/call","params":{"name":"moasis_release_resume","arguments":{"job_id_or_app":"detox","owner":"test","platform":"android"}}}"#,
            "127.0.0.1",
            8899,
        );
        let blocked = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":31,"method":"tools/call","params":{"name":"moasis_release_checkpoint","arguments":{"job_id":"detox-android","status":"blocked","blocker":"Missing demo video URL","next_action":"Ask user for URL","expected_revision":1}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(blocked.contains("user_report_required"), "got: {blocked}");
        assert!(blocked.contains("Missing demo video URL"), "got: {blocked}");

        std::env::remove_var("MOASIS_RELEASE_DIR");
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn submitted_checkpoint_auto_schedules_resume_and_lists() {
        let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let temp = std::env::temp_dir().join(format!("moasis_mcp_sched_test_{}", std::process::id()));
        let jobs_dir = temp.join("release-jobs");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&jobs_dir).unwrap();
        std::env::set_var("MOASIS_RELEASE_DIR", &jobs_dir);

        let _ = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":40,"method":"tools/call","params":{"name":"moasis_release_resume","arguments":{"job_id_or_app":"detox","owner":"test","platform":"android"}}}"#,
            "127.0.0.1",
            8899,
        );
        let submitted = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":41,"method":"tools/call","params":{"name":"moasis_release_checkpoint","arguments":{"job_id":"detox-android","step":"closed-test-review","status":"submitted","next_action":"Verify opt-in link","check_urls":["https://play.google.com/apps/testing/com.isle.app"],"expected_revision":1}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(submitted.contains("scheduled_resume"), "got: {submitted}");
        assert!(submitted.contains("14400"), "got: {submitted}");
        assert!(submitted.contains("auto_heuristic"), "got: {submitted}");

        let listed = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"moasis_release_schedules_list","arguments":{}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(listed.contains("detox-android"), "got: {listed}");
        assert!(listed.contains("apps/testing/com.isle.app"), "got: {listed}");

        let cancelled = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":43,"method":"tools/call","params":{"name":"moasis_release_schedule_resume","arguments":{"job_id":"detox-android","cancel":true}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(cancelled.contains("cancelled"), "got: {cancelled}");

        std::env::remove_var("MOASIS_RELEASE_DIR");
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn offline_preflight_fallback_and_status_capability() {
        let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let status = build_moasis_status("127.0.0.1", 1, &release_hub::release_dir());
        assert!(status.contains("\"offline_capable\":true"), "got: {status}");

        let temp = std::env::temp_dir().join(format!("moasis_preflight_test_{}", std::process::id()));
        let script_dir = temp.join("src/features/release");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&script_dir).unwrap();
        let script_path = script_dir.join("StorePreflight.js");
        fs::write(&script_path, "module.exports = { StorePreflight: class {} };").unwrap();

        std::env::set_var("MOASIS_WORKSPACE_DIR", &temp);
        assert_eq!(resolve_store_preflight_script(), Some(script_path));
        std::env::remove_var("MOASIS_WORKSPACE_DIR");
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn waiting_user_checkpoint_arms_handoff_and_wait_tools_work() {
        let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let temp = std::env::temp_dir().join(format!("moasis_mcp_handoff_test_{}", std::process::id()));
        let jobs_dir = temp.join("release-jobs");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&jobs_dir).unwrap();
        std::env::set_var("MOASIS_RELEASE_DIR", &jobs_dir);
        std::env::set_var("THREEF_DISABLE_EXTERNAL_OPEN", "1");
        std::env::set_var("THREEF_DISABLE_VDM", "1");
        std::env::set_var("MOASIS_DISABLE_AUTO_RESUME_CHAT", "1");
        std::env::set_var("THREEF_CONTROL_FILE", temp.join("missing-ctrl.json"));

        let _ = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":50,"method":"tools/call","params":{"name":"moasis_release_resume","arguments":{"job_id_or_app":"detox","owner":"test","platform":"ios"}}}"#,
            "127.0.0.1",
            8899,
        );
        let waiting_resp = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":51,"method":"tools/call","params":{"name":"moasis_release_checkpoint","arguments":{"job_id":"detox-ios","step":"asc-login","status":"waiting_user","blocker":"Apple ID 2FA required","next_action":"Complete 2FA in 3F Browser","browser_url":"https://appstoreconnect.apple.com","expected_revision":1}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(waiting_resp.contains("handoff_id"), "got: {waiting_resp}");
        assert!(waiting_resp.contains("threef://handoff?"), "got: {waiting_resp}");

        let status_resp = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":52,"method":"tools/call","params":{"name":"threef_handoff_status","arguments":{}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(status_resp.contains("waiting_user"), "got: {status_resp}");
        assert!(status_resp.contains("detox-ios"), "got: {status_resp}");

        // Complete via signal, then verify threef_wait_handoff immediately returns completed+resumed
        let _ = threef_browser::handle_handoff_complete_signal(
            &jobs_dir,
            None,
            "user_button",
            Some("https://appstoreconnect.apple.com/apps"),
            Some("App Store Connect"),
            Some("detox-ios"),
        )
        .unwrap();

        let wait_resp = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":53,"method":"tools/call","params":{"name":"threef_wait_handoff","arguments":{"timeout_secs":1}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(wait_resp.contains("completed"), "got: {wait_resp}");
        assert!(wait_resp.contains("resumed"), "got: {wait_resp}");

        std::env::remove_var("MOASIS_RELEASE_DIR");
        std::env::remove_var("THREEF_DISABLE_EXTERNAL_OPEN");
        std::env::remove_var("THREEF_DISABLE_VDM");
        std::env::remove_var("MOASIS_DISABLE_AUTO_RESUME_CHAT");
        std::env::remove_var("THREEF_CONTROL_FILE");
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn compact_resume_checkpoint_handoff_and_session_handoff_mcp_work() {
        let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let temp = std::env::temp_dir().join(format!(
            "moasis_mcp_slice_handoff_test_{}_{}",
            std::process::id(),
            release_hub::now_unix_secs()
        ));
        let jobs_dir = temp.join("release-jobs");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&jobs_dir).unwrap();
        std::env::set_var("MOASIS_RELEASE_DIR", &jobs_dir);

        // 1. Compact resume
        let resume_resp = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":60,"method":"tools/call","params":{"name":"moasis_release_resume","arguments":{"job_id_or_app":"detox","platform":"ios","compact":true}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(!resume_resp.contains("\"isError\":true"), "got: {resume_resp}");
        assert!(resume_resp.contains("\\\"compact\\\":true"), "got: {resume_resp}");

        // 2. Checkpoint with handoff_new_chat=true & handoff_spawn=false returns compact handoff_chat
        let ckpt_resp = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":61,"method":"tools/call","params":{"name":"moasis_release_checkpoint","arguments":{"job_id":"detox-ios","step":"asc-metadata","status":"in_progress","next_action":"Submit iOS build for review","evidence":"Metadata & screenshots saved","expected_revision":1,"handoff_new_chat":true,"handoff_spawn":false}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(!ckpt_resp.contains("\"isError\":true"), "got: {ckpt_resp}");
        assert!(ckpt_resp.contains("handoff_chat"), "got: {ckpt_resp}");
        assert!(ckpt_resp.contains("compact_prompt"), "got: {ckpt_resp}");

        // 3. Standalone moasis_session_handoff with spawn=false
        let standalone = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":62,"method":"tools/call","params":{"name":"moasis_session_handoff","arguments":{"goal":"Refactor browser handoff","completed":"Added unit tests","next_slice":"Update docs and verify install","files":["src/mcp.rs","README.md"],"spawn":false}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(!standalone.contains("\"isError\":true"), "got: {standalone}");
        assert!(standalone.contains("Refactor browser handoff"), "got: {standalone}");
        assert!(standalone.contains("src/mcp.rs"), "got: {standalone}");

        // 4. Compact parallel plan
        let par_resp = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":63,"method":"tools/call","params":{"name":"moasis_release_parallel_plan","arguments":{"targets":"detox:ios,detox:android","compact":true}}}"#,
            "127.0.0.1",
            8899,
        )
        .unwrap();
        assert!(!par_resp.contains("\"isError\":true"), "got: {par_resp}");
        assert!(par_resp.contains("\\\"compact\\\":true"), "got: {par_resp}");

        std::env::remove_var("MOASIS_RELEASE_DIR");
        let _ = fs::remove_dir_all(&temp);
    }
}
