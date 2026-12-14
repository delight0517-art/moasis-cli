use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{extract_json_string_field, json_escape};

const DEFAULT_SHARED_GDRIVE_WIN_KO: &str =
    "G:\\내 드라이브\\AppSync_Workspace\\moasis-journal";

const DEFAULT_SHARED_GDRIVE_WIN_EN: &str =
    "G:\\My Drive\\AppSync_Workspace\\moasis-journal";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalEntry {
    pub timestamp_secs: u64,
    pub project: String,
    pub fingerprint: String,
    pub status: String,
    pub prompt: String,
    pub reply: String,
    pub origin_platform: String,
}

pub fn current_platform() -> &'static str {
    if let Ok(val) = env::var("MOASIS_PLATFORM") {
        let trimmed = val.trim().to_ascii_lowercase();
        if trimmed == "windows" || trimmed == "win" {
            return "windows";
        } else if trimmed == "macos" || trimmed == "mac" || trimmed == "darwin" {
            return "macos";
        } else if trimmed == "linux" {
            return "linux";
        }
    }
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

pub fn sanitize_project_name(project: &str) -> String {
    let cleaned: String = project
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn normalize_prompt(prompt: &str) -> String {
    prompt.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn compute_fingerprint(
    project: &str,
    prompt: &str,
    manager: bool,
    model: &str,
    effort: &str,
) -> String {
    let key = format!(
        "{}\x1f{}\x1f{}\x1f{}\x1f{}",
        sanitize_project_name(project),
        normalize_prompt(prompt),
        if manager { "1" } else { "0" },
        model.trim().to_ascii_lowercase(),
        effort.trim().to_ascii_lowercase()
    );
    // Deterministic 64-bit FNV-1a hash
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

pub fn journal_dir() -> PathBuf {
    if let Ok(val) = env::var("MOASIS_JOURNAL_DIR") {
        if !val.trim().is_empty() {
            return PathBuf::from(val.trim());
        }
    }
    crate::user_home_dir()
        .join(".local")
        .join("share")
        .join("moasis")
        .join("journal")
}

pub fn resolve_shared_journal_dir() -> Option<PathBuf> {
    if let Ok(val) = env::var("MOASIS_SHARED_JOURNAL_DIR") {
        let val_trim = val.trim();
        if val_trim == "none" || val_trim == "disabled" || val_trim == "off" {
            return None;
        }
        if !val_trim.is_empty() {
            let path = PathBuf::from(val_trim);
            return Some(path);
        }
    }

    let os = current_platform();
    if os == "windows" {
        let p1 = PathBuf::from(DEFAULT_SHARED_GDRIVE_WIN_KO);
        if p1.parent().map(|p| p.exists()).unwrap_or(false) || p1.exists() {
            return Some(p1);
        }
        let p2 = PathBuf::from(DEFAULT_SHARED_GDRIVE_WIN_EN);
        if p2.parent().map(|p| p.exists()).unwrap_or(false) || p2.exists() {
            return Some(p2);
        }
        if let Ok(userprofile) = env::var("USERPROFILE") {
            let p3 = PathBuf::from(userprofile)
                .join("Google Drive")
                .join("AppSync_Workspace")
                .join("moasis-journal");
            if p3.parent().map(|p| p.exists()).unwrap_or(false) || p3.exists() {
                return Some(p3);
            }
        }
        return Some(PathBuf::from(DEFAULT_SHARED_GDRIVE_WIN_KO));
    } else {
        if let Ok(home) = env::var("HOME") {
            let cloud_storage = PathBuf::from(home).join("Library").join("CloudStorage");
            if cloud_storage.exists() {
                if let Ok(entries) = fs::read_dir(&cloud_storage) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if name.starts_with("GoogleDrive") {
                            let candidate = entry
                                .path()
                                .join("My Drive")
                                .join("AppSync_Workspace")
                                .join("moasis-journal");
                            if candidate.parent().map(|p| p.exists()).unwrap_or(false)
                                || candidate.exists()
                            {
                                return Some(candidate);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

pub fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

pub fn project_file(dir: &Path, project: &str) -> PathBuf {
    dir.join(format!("{}.jsonl", sanitize_project_name(project)))
}

fn append_entry_to_target(dir: &Path, entry: &JournalEntry) -> Result<(), String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("Failed to create journal dir {}: {e}", dir.display()))?;
    let path = project_file(dir, &entry.project);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("Failed to open journal {}: {e}", path.display()))?;
    let origin = if entry.origin_platform.is_empty() {
        current_platform().to_string()
    } else {
        entry.origin_platform.clone()
    };
    let line = format!(
        "{{\"timestamp_secs\":{},\"project\":{},\"fingerprint\":{},\"status\":{},\"prompt\":{},\"reply\":{},\"origin_platform\":{}}}\n",
        entry.timestamp_secs,
        json_escape(&sanitize_project_name(&entry.project)),
        json_escape(&entry.fingerprint),
        json_escape(&entry.status),
        json_escape(&entry.prompt),
        json_escape(&truncate_chars(&entry.reply, 4000)),
        json_escape(&origin)
    );
    file.write_all(line.as_bytes())
        .map_err(|e| format!("Failed to write journal {}: {e}", path.display()))
}

pub fn append_entry(dir: &Path, entry: &JournalEntry) -> Result<(), String> {
    append_entry_to_target(dir, entry)?;

    // Mirror to shared Google Drive journal if available
    if let Some(shared_dir) = resolve_shared_journal_dir() {
        if shared_dir.as_path() != dir {
            let _ = append_entry_to_target(&shared_dir, entry);
        }
    }
    Ok(())
}

fn load_entries_from_dir(dir: &Path, project: &str) -> Result<Vec<JournalEntry>, String> {
    let path = project_file(dir, project);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read journal {}: {e}", path.display()))?;
    let mut entries = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let timestamp_secs = extract_json_string_field(trimmed, "timestamp_secs")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let proj = extract_json_string_field(trimmed, "project")
            .unwrap_or_else(|| sanitize_project_name(project));
        let fingerprint = match extract_json_string_field(trimmed, "fingerprint") {
            Some(fp) => fp,
            None => continue,
        };
        let status = extract_json_string_field(trimmed, "status").unwrap_or_else(|| "unknown".into());
        let prompt = extract_json_string_field(trimmed, "prompt").unwrap_or_default();
        let reply = extract_json_string_field(trimmed, "reply").unwrap_or_default();
        let origin_platform = extract_json_string_field(trimmed, "origin_platform")
            .unwrap_or_else(|| "macos".into());
        entries.push(JournalEntry {
            timestamp_secs,
            project: proj,
            fingerprint,
            status,
            prompt,
            reply,
            origin_platform,
        });
    }
    Ok(entries)
}

pub fn load_entries(dir: &Path, project: &str) -> Result<Vec<JournalEntry>, String> {
    let mut entries = load_entries_from_dir(dir, project)?;

    // Merge shared journal entries if available and different
    if let Some(shared_dir) = resolve_shared_journal_dir() {
        if shared_dir.as_path() != dir && shared_dir.exists() {
            if let Ok(shared_entries) = load_entries_from_dir(&shared_dir, project) {
                for se in shared_entries {
                    if !entries.iter().any(|e| {
                        e.fingerprint == se.fingerprint && e.timestamp_secs == se.timestamp_secs
                    }) {
                        entries.push(se);
                    }
                }
            }
        }
    }

    entries.sort_by_key(|e| e.timestamp_secs);
    Ok(entries)
}

pub fn find_completed_duplicate(
    dir: &Path,
    project: &str,
    fingerprint: &str,
) -> Result<Option<JournalEntry>, String> {
    let entries = load_entries(dir, project)?;
    Ok(entries
        .into_iter()
        .rev()
        .find(|e| e.fingerprint == fingerprint && e.status == "completed"))
}

pub fn list_projects(dir: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    if dir.exists() {
        if let Ok(read_dir) = fs::read_dir(dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        names.push(stem.to_string());
                    }
                }
            }
        }
    }
    // Also check shared directory projects
    if let Some(shared_dir) = resolve_shared_journal_dir() {
        if shared_dir.as_path() != dir && shared_dir.exists() {
            if let Ok(read_dir) = fs::read_dir(&shared_dir) {
                for entry in read_dir.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                            let item = stem.to_string();
                            if !names.contains(&item) {
                                names.push(item);
                            }
                        }
                    }
                }
            }
        }
    }
    names.sort();
    names.dedup();
    Ok(names)
}

pub fn is_mac_exclusive_task(prompt: &str, project: &str) -> Option<&'static str> {
    let combined = format!("{} {}", prompt, project).to_ascii_lowercase();
    let lower_prompt = prompt.to_ascii_lowercase();

    let clean_proj = sanitize_project_name(project);
    if clean_proj == "suup-allimi" || clean_proj.contains("ios") {
        return Some("iOS 프로젝트");
    }

    if combined.contains("애플스토어")
        || combined.contains("애플 스토어")
        || combined.contains("앱스토어")
        || combined.contains("앱 스토어")
        || combined.contains("app store")
        || combined.contains("appstore")
        || combined.contains("apple store")
    {
        return Some("애플 앱스토어(App Store) 등록 및 심사");
    }

    if combined.contains("app store connect")
        || combined.contains("asc")
        || combined.contains("testflight")
        || combined.contains("테스트플라이트")
    {
        return Some("App Store Connect (ASC) / TestFlight 배포");
    }

    if combined.contains("xcode")
        || combined.contains("xcodebuild")
        || combined.contains("devicectl")
        || combined.contains("provisioning profile")
        || combined.contains("ios-deploy")
    {
        return Some("Xcode / devicectl iOS 빌드·배포");
    }

    if combined.contains("mac app store")
        || combined.contains("맥 앱스토어")
        || combined.contains("mas")
        || combined.contains("electron-mas")
    {
        return Some("macOS Mac App Store (MAS) 빌드·심사");
    }

    if lower_prompt.split_whitespace().any(|w| w == "ios" || w == "ipa" || w == "dmg") {
        return Some("iOS/macOS 네이티브 바이너리 (IPA/DMG)");
    }

    None
}

pub fn write_handoff_manifest() -> Result<PathBuf, String> {
    let jdir = journal_dir();
    let projects = list_projects(&jdir).unwrap_or_default();
    let mut completed_tasks_json = Vec::new();

    for p in &projects {
        if let Ok(entries) = load_entries(&jdir, p) {
            for e in entries {
                if e.status == "completed" {
                    completed_tasks_json.push(format!(
                        "{{\"project\":{},\"fingerprint\":{},\"timestamp_secs\":{},\"origin\":{},\"prompt\":{},\"reply\":{}}}",
                        json_escape(&e.project),
                        json_escape(&e.fingerprint),
                        e.timestamp_secs,
                        json_escape(&e.origin_platform),
                        json_escape(&truncate_chars(&e.prompt, 100)),
                        json_escape(&truncate_chars(&e.reply, 200))
                    ));
                }
            }
        }
    }

    let manifest = format!(
        "{{\n  \"version\": 1,\n  \"updated_at_secs\": {},\n  \"updated_by\": \"moasis-mac\",\n  \"platform_invariants\": {{\n    \"mac_exclusive\": [\n      \"ios\",\n      \"app_store_connect\",\n      \"xcode\",\n      \"mas_review_deploy\"\n    ],\n    \"windows_rule\": \"Windows skips Mac/iOS-exclusive tasks (Xcode, App Store Connect, MAS) and avoids duplicating tasks already completed on Mac.\"\n  }},\n  \"completed_tasks_count\": {},\n  \"completed_tasks\": [\n    {}\n  ]\n}}\n",
        current_unix_secs(),
        completed_tasks_json.len(),
        completed_tasks_json.join(",\n    ")
    );

    // 1. Google Drive AppSync_Workspace/moasis-handoff.json
    if let Some(shared_dir) = resolve_shared_journal_dir() {
        if let Some(parent) = shared_dir.parent() {
            let manifest_path = parent.join("moasis-handoff.json");
            let _ = fs::write(&manifest_path, &manifest);
        }
    }

    // 2. Local ~/.mac-windows-handoff/moasis-handoff.json
    let handoff_dir = crate::user_home_dir().join(".mac-windows-handoff");
    let _ = fs::create_dir_all(&handoff_dir);
    let local_path = handoff_dir.join("moasis-handoff.json");
    fs::write(&local_path, &manifest)
        .map_err(|e| format!("Failed to write {}: {e}", local_path.display()))?;
    Ok(local_path)
}

pub fn response_has_turn_error(http_status: u16, body: &str) -> bool {
    http_status >= 400
        || body.contains("\"type\":\"error\"")
        || body.contains("\"type\": \"error\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "moasis_journal_test_{}_{}_{}",
            label,
            std::process::id(),
            current_unix_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn test_fingerprint_normalization_and_project_isolation() {
        let fp1 = compute_fingerprint("MyApp", "앱  상태\n확인해줘", true, "auto", "low");
        let fp2 = compute_fingerprint("myapp", "  앱 상태 확인해줘 ", true, "auto", "low");
        let fp3 = compute_fingerprint("other-app", "앱 상태 확인해줘", true, "auto", "low");
        assert_eq!(fp1, fp2);
        assert_ne!(fp1, fp3);
    }

    #[test]
    fn test_append_and_find_completed_duplicate_ignores_failed() {
        let dir = temp_dir("dedup");
        let proj = format!("for-ai-test-{}", current_unix_secs());
        let fp = compute_fingerprint(&proj, "배포 체크", false, "auto", "low");
        append_entry(
            &dir,
            &JournalEntry {
                timestamp_secs: 100,
                project: proj.clone(),
                fingerprint: fp.clone(),
                status: "failed".to_string(),
                prompt: "배포 체크".to_string(),
                reply: "provider_auth_failed".to_string(),
                origin_platform: "macos".to_string(),
            },
        )
        .unwrap();
        assert!(find_completed_duplicate(&dir, &proj, &fp).unwrap().is_none());

        append_entry(
            &dir,
            &JournalEntry {
                timestamp_secs: 200,
                project: proj.clone(),
                fingerprint: fp.clone(),
                status: "completed".to_string(),
                prompt: "배포 체크".to_string(),
                reply: "모든 점검 통과".to_string(),
                origin_platform: "macos".to_string(),
            },
        )
        .unwrap();
        let found = find_completed_duplicate(&dir, &proj, &fp)
            .unwrap()
            .expect("completed duplicate must be found");
        assert_eq!(found.reply, "모든 점검 통과");
        assert_eq!(found.origin_platform, "macos");
        let projects = list_projects(&dir).unwrap();
        assert!(projects.contains(&proj));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_mac_exclusive_task() {
        assert!(is_mac_exclusive_task("앱스토어 출시 확인해줘", "default").is_some());
        assert!(is_mac_exclusive_task("애플스토어 심사 확인해줘", "my-ios-app").is_some());
        assert!(is_mac_exclusive_task("xcode 빌드 실행", "my-app").is_some());
        assert!(is_mac_exclusive_task("ASC 필수 계약 상태 확인", "default").is_some());
        assert!(is_mac_exclusive_task("ios 테스트", "default").is_some());
        assert!(is_mac_exclusive_task("일반 데이터 정리해줘", "general-task").is_none());
    }

    #[test]
    fn test_platform_detection() {
        let p = current_platform();
        assert!(p == "macos" || p == "windows" || p == "linux");
    }

    #[test]
    fn test_response_has_turn_error() {
        assert!(response_has_turn_error(409, "{}"));
        assert!(response_has_turn_error(200, "data: {\"type\":\"error\",\"message\":\"fail\"}\n"));
        assert!(response_has_turn_error(200, "{\"type\": \"error\"}"));
        assert!(!response_has_turn_error(200, "data: {\"type\":\"assistant_message\",\"text\":\"ok\"}\n"));
    }
}
