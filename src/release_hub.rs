use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{
    extract_json_bool_field, extract_json_string_array, extract_json_string_field,
    extract_json_u64_field, json_escape,
};

const MAX_EVIDENCE_ITEMS: usize = 40;
const VALID_STATUSES: &[&str] = &[
    "queued",
    "in_progress",
    "waiting_user",
    "blocked",
    "submitted",
    "released",
];
const VALID_PLATFORMS: &[&str] = &["ios", "macos", "android", "windows", "steam", "web", "all"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseJob {
    pub job_id: String,
    pub app: String,
    pub platform: String,
    pub version: String,
    pub status: String,
    pub current_step: String,
    pub completed_steps: Vec<String>,
    pub next_action: String,
    pub blocker: String,
    pub owner: String,
    pub evidence: Vec<String>,
    pub browser_url: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub revision: u64,
    pub resume_at: u64,
    pub resume_reason: String,
}

#[derive(Debug, Default, Clone)]
pub struct CheckpointInput {
    pub job_id: String,
    pub step: Option<String>,
    pub status: Option<String>,
    pub next_action: Option<String>,
    pub blocker: Option<String>,
    pub evidence: Option<String>,
    pub version: Option<String>,
    pub browser_url: Option<String>,
    pub owner: Option<String>,
    pub expected_revision: Option<u64>,
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn release_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("MOASIS_RELEASE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    crate::user_home_dir()
        .join(".local")
        .join("share")
        .join("moasis")
        .join("release-jobs")
}

pub fn sanitize_id(raw: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '_' || lower == '-' {
            if lower == '-' {
                if !prev_dash && !out.is_empty() {
                    out.push('-');
                    prev_dash = true;
                }
            } else {
                out.push(lower);
                prev_dash = false;
            }
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        return Err("Invalid empty identifier (expected [a-z0-9_-])".to_string());
    }
    if out.len() > 80 {
        out.truncate(80);
        while out.ends_with('-') {
            out.pop();
        }
    }
    if out.is_empty() || !out.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return Err("Invalid identifier".to_string());
    }
    Ok(out)
}

fn validate_status(status: &str) -> Result<String, String> {
    let s = status.trim().to_ascii_lowercase();
    if VALID_STATUSES.contains(&s.as_str()) {
        Ok(s)
    } else {
        Err(format!(
            "Invalid status '{status}' (supported: {})",
            VALID_STATUSES.join(", ")
        ))
    }
}

fn validate_platform(platform: &str) -> Result<String, String> {
    let p = platform.trim().to_ascii_lowercase();
    if VALID_PLATFORMS.contains(&p.as_str()) {
        Ok(p)
    } else {
        Err(format!(
            "Invalid platform '{platform}' (supported: {})",
            VALID_PLATFORMS.join(", ")
        ))
    }
}

fn job_path(dir: &Path, job_id: &str) -> Result<PathBuf, String> {
    let safe = sanitize_id(job_id)?;
    Ok(dir.join(format!("{safe}.json")))
}

struct FileLockGuard {
    path: PathBuf,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_job_lock(dir: &Path, key: &str) -> Result<FileLockGuard, String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("Failed to create release dir {}: {e}", dir.display()))?;
    let safe = sanitize_id(key)?;
    let lock_path = dir.join(format!(".{safe}.lock"));
    for _attempt in 0..50 {
        match OpenOptions::new().write(true).create_new(true).open(&lock_path) {
            Ok(mut file) => {
                let _ = writeln!(file, "{}", std::process::id());
                return Ok(FileLockGuard { path: lock_path });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Recover stale lock older than 30 seconds
                if let Ok(meta) = fs::metadata(&lock_path) {
                    if let Ok(modified) = meta.modified() {
                        if modified.elapsed().unwrap_or_default() > Duration::from_secs(30) {
                            let _ = fs::remove_file(&lock_path);
                            continue;
                        }
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                return Err(format!("Failed to acquire lock {}: {e}", lock_path.display()));
            }
        }
    }
    Err(format!("Timeout waiting for release job lock {}", lock_path.display()))
}

fn truncate_utf8(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if max_chars == 0 {
        return String::new();
    }
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = trimmed.chars().take(keep).collect();
    out.push('…');
    out
}

fn string_array_to_json(items: &[String]) -> String {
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

/// Serialize a `ReleaseJob` in compact form (only recent steps/evidence) to save LLM context tokens.
pub fn job_to_compact_json(job: &ReleaseJob) -> String {
    let recent_steps_start = job.completed_steps.len().saturating_sub(4);
    let recent_steps: Vec<String> = job.completed_steps[recent_steps_start..].to_vec();
    let recent_ev_start = job.evidence.len().saturating_sub(3);
    let recent_ev: Vec<String> = job.evidence[recent_ev_start..]
        .iter()
        .map(|item| truncate_utf8(item, 200))
        .collect();
    format!(
        "{{\"job_id\":{},\"app\":{},\"platform\":{},\"version\":{},\"status\":{},\"current_step\":{},\"completed_steps_count\":{},\"recent_completed_steps\":{},\"next_action\":{},\"blocker\":{},\"owner\":{},\"evidence_count\":{},\"recent_evidence\":{},\"browser_url\":{},\"updated_at\":{},\"revision\":{},\"resume_at\":{},\"resume_reason\":{},\"compact\":true}}",
        json_escape(&job.job_id),
        json_escape(&job.app),
        json_escape(&job.platform),
        json_escape(&job.version),
        json_escape(&job.status),
        json_escape(&job.current_step),
        job.completed_steps.len(),
        string_array_to_json(&recent_steps),
        json_escape(&truncate_utf8(&job.next_action, 280)),
        json_escape(&truncate_utf8(&job.blocker, 240)),
        json_escape(&job.owner),
        job.evidence.len(),
        string_array_to_json(&recent_ev),
        json_escape(&job.browser_url),
        job.updated_at,
        job.revision,
        job.resume_at,
        json_escape(&truncate_utf8(&job.resume_reason, 200))
    )
}

pub fn job_to_json(job: &ReleaseJob) -> String {
    format!(
        "{{\"job_id\":{},\"app\":{},\"platform\":{},\"version\":{},\"status\":{},\"current_step\":{},\"completed_steps\":{},\"next_action\":{},\"blocker\":{},\"owner\":{},\"evidence\":{},\"browser_url\":{},\"created_at\":{},\"updated_at\":{},\"revision\":{},\"resume_at\":{},\"resume_reason\":{}}}",
        json_escape(&job.job_id),
        json_escape(&job.app),
        json_escape(&job.platform),
        json_escape(&job.version),
        json_escape(&job.status),
        json_escape(&job.current_step),
        string_array_to_json(&job.completed_steps),
        json_escape(&job.next_action),
        json_escape(&job.blocker),
        json_escape(&job.owner),
        string_array_to_json(&job.evidence),
        json_escape(&job.browser_url),
        job.created_at,
        job.updated_at,
        job.revision,
        job.resume_at,
        json_escape(&job.resume_reason)
    )
}

pub fn jobs_to_json(jobs: &[ReleaseJob]) -> String {
    let mut out = String::from("{\"count\":");
    out.push_str(&jobs.len().to_string());
    out.push_str(",\"jobs\":[");
    for (idx, job) in jobs.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&job_to_json(job));
    }
    out.push_str("]}");
    out
}

fn parse_job_json(raw: &str) -> Result<ReleaseJob, String> {
    let job_id = extract_json_string_field(raw, "job_id")
        .ok_or_else(|| "ReleaseJob missing job_id".to_string())?;
    let app = extract_json_string_field(raw, "app").unwrap_or_else(|| job_id.clone());
    let platform = extract_json_string_field(raw, "platform").unwrap_or_else(|| "ios".to_string());
    let version = extract_json_string_field(raw, "version").unwrap_or_default();
    let status = extract_json_string_field(raw, "status").unwrap_or_else(|| "in_progress".to_string());
    let current_step = extract_json_string_field(raw, "current_step").unwrap_or_else(|| "preflight".to_string());
    let completed_steps = extract_json_string_array(raw, "completed_steps");
    let next_action = extract_json_string_field(raw, "next_action").unwrap_or_default();
    let blocker = extract_json_string_field(raw, "blocker").unwrap_or_default();
    let owner = extract_json_string_field(raw, "owner").unwrap_or_default();
    let evidence = extract_json_string_array(raw, "evidence");
    let browser_url = extract_json_string_field(raw, "browser_url").unwrap_or_default();
    let created_at = extract_json_u64_field(raw, "created_at").unwrap_or(0);
    let updated_at = extract_json_u64_field(raw, "updated_at").unwrap_or(created_at);
    let revision = extract_json_u64_field(raw, "revision").unwrap_or(1);
    let resume_at = extract_json_u64_field(raw, "resume_at").unwrap_or(0);
    let resume_reason = extract_json_string_field(raw, "resume_reason").unwrap_or_default();
    Ok(ReleaseJob {
        job_id,
        app,
        platform,
        version,
        status,
        current_step,
        completed_steps,
        next_action,
        blocker,
        owner,
        evidence,
        browser_url,
        created_at,
        updated_at,
        revision,
        resume_at,
        resume_reason,
    })
}

pub fn save_job(dir: &Path, job: &ReleaseJob) -> Result<(), String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("Failed to create release dir {}: {e}", dir.display()))?;
    crate::restrict_dir_permissions(dir);
    let target = job_path(dir, &job.job_id)?;
    let safe = sanitize_id(&job.job_id)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".{safe}.{}.{nanos}.tmp", std::process::id()));
    let encoded = format!("{}\n", job_to_json(job));
    fs::write(&tmp, encoded.as_bytes())
        .map_err(|e| format!("Failed to write temp release job {}: {e}", tmp.display()))?;
    crate::restrict_file_permissions(&tmp)?;
    fs::rename(&tmp, &target)
        .map_err(|e| format!("Failed to rename release job {}: {e}", target.display()))?;
    Ok(())
}

fn archive_released_job(dir: &Path, job: &ReleaseJob) {
    let archive_dir = dir.join("archive");
    if fs::create_dir_all(&archive_dir).is_ok() {
        crate::restrict_dir_permissions(&archive_dir);
        if let Ok(safe) = sanitize_id(&job.job_id) {
            let dest = archive_dir.join(format!("{safe}-{}.json", job.updated_at));
            let _ = fs::write(&dest, format!("{}\n", job_to_json(job)).as_bytes());
        }
    }
}

pub fn load_job(dir: &Path, job_id: &str) -> Result<Option<ReleaseJob>, String> {
    let target = job_path(dir, job_id)?;
    if !target.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&target)
        .map_err(|e| format!("Failed to read release job {}: {e}", target.display()))?;
    parse_job_json(&raw).map(Some)
}

pub fn list_jobs(
    dir: &Path,
    app_filter: Option<&str>,
    status_filter: Option<&str>,
) -> Result<Vec<ReleaseJob>, String> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let normalized_status = match status_filter {
        Some(s) if !s.trim().is_empty() => Some(validate_status(s)?),
        _ => None,
    };
    let normalized_app = app_filter
        .map(|a| a.trim().to_ascii_lowercase())
        .filter(|a| !a.is_empty());

    let mut jobs = Vec::new();
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("Failed to read release dir {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(job) = parse_job_json(&raw) else {
            continue;
        };
        if let Some(ref st) = normalized_status {
            if &job.status != st {
                continue;
            }
        }
        if let Some(ref app_needle) = normalized_app {
            let job_app_lower = job.app.to_ascii_lowercase();
            let job_id_lower = job.job_id.to_ascii_lowercase();
            if job_app_lower != *app_needle && !job_id_lower.contains(app_needle) {
                continue;
            }
        }
        jobs.push(job);
    }
    jobs.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.job_id.cmp(&b.job_id)));
    Ok(jobs)
}

pub fn resume_job(
    dir: &Path,
    job_id_or_app: &str,
    owner: Option<&str>,
    platform: Option<&str>,
) -> Result<(ReleaseJob, bool), String> {
    let trimmed = job_id_or_app.trim();
    if trimmed.is_empty() {
        return Err("job_id_or_app must not be empty".to_string());
    }
    let clean_owner = owner.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let _lock = acquire_job_lock(dir, trimmed)?;

    if let Ok(Some(mut existing)) = load_job(dir, trimmed) {
        if existing.status != "released" {
            if let Some(new_owner) = clean_owner {
                if existing.owner != new_owner {
                    existing.owner = new_owner;
                    existing.updated_at = now_unix_secs();
                    existing.revision += 1;
                    save_job(dir, &existing)?;
                }
            }
            return Ok((existing, false));
        }
        archive_released_job(dir, &existing);
        let plat = match platform {
            Some(p) if !p.trim().is_empty() => validate_platform(p)?,
            _ => existing.platform.clone(),
        };
        let now = now_unix_secs();
        let fresh = ReleaseJob {
            job_id: existing.job_id,
            app: existing.app,
            platform: plat,
            version: String::new(),
            status: "in_progress".to_string(),
            current_step: "preflight".to_string(),
            completed_steps: Vec::new(),
            next_action: "Run preflight and inspect current build/ASC status".to_string(),
            blocker: String::new(),
            owner: clean_owner.unwrap_or_default(),
            evidence: Vec::new(),
            browser_url: String::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            resume_at: 0,
            resume_reason: String::new(),
        };
        save_job(dir, &fresh)?;
        return Ok((fresh, true));
    }

    let existing_jobs = list_jobs(dir, None, None)?;
    let needle_lower = trimmed.to_ascii_lowercase();
    let needle_sanitized = sanitize_id(trimmed).unwrap_or_else(|_| needle_lower.clone());
    if let Some(mut matched) = existing_jobs.into_iter().find(|job| {
        if job.status == "released" {
            return false;
        }
        if let Some(plat) = platform {
            if !plat.trim().is_empty() && !job.platform.eq_ignore_ascii_case(plat.trim()) {
                return false;
            }
        }
        let app_sanitized = sanitize_id(&job.app).unwrap_or_default();
        job.app.eq_ignore_ascii_case(trimmed)
            || app_sanitized == needle_sanitized
            || job.job_id == needle_sanitized
    }) {
        if let Some(new_owner) = clean_owner {
            if matched.owner != new_owner {
                matched.owner = new_owner;
                matched.updated_at = now_unix_secs();
                matched.revision += 1;
                save_job(dir, &matched)?;
            }
        }
        return Ok((matched, false));
    }

    let plat = match platform {
        Some(p) if !p.trim().is_empty() => validate_platform(p)?,
        _ => "ios".to_string(),
    };
    let app_slug = sanitize_id(trimmed)?;
    let job_id = if app_slug.ends_with(&format!("-{plat}")) {
        app_slug.clone()
    } else {
        sanitize_id(&format!("{app_slug}-{plat}"))?
    };
    if let Ok(Some(old_released)) = load_job(dir, &job_id) {
        if old_released.status == "released" {
            archive_released_job(dir, &old_released);
        }
    }
    let now = now_unix_secs();
    let job = ReleaseJob {
        job_id,
        app: trimmed.to_string(),
        platform: plat,
        version: String::new(),
        status: "in_progress".to_string(),
        current_step: "preflight".to_string(),
        completed_steps: Vec::new(),
        next_action: "Run preflight and inspect current build/ASC status".to_string(),
        blocker: String::new(),
        owner: clean_owner.unwrap_or_default(),
        evidence: Vec::new(),
        browser_url: String::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        resume_at: 0,
        resume_reason: String::new(),
    };
    save_job(dir, &job)?;
    Ok((job, true))
}

pub fn checkpoint_job(dir: &Path, input: CheckpointInput) -> Result<ReleaseJob, String> {
    let _lock = acquire_job_lock(dir, &input.job_id)?;
    let mut job = load_job(dir, &input.job_id)?
        .ok_or_else(|| format!("Release job '{}' not found", input.job_id))?;

    if let Some(expected) = input.expected_revision {
        if expected != job.revision {
            return Err(format!(
                "revision_conflict: expected {expected}, current {} for '{}'",
                job.revision, job.job_id
            ));
        }
    }

    if job.status == "released" {
        return Err(format!(
            "cannot_checkpoint_released_job: '{}' is already released (call moasis_release_resume to archive and start a new release cycle)",
            job.job_id
        ));
    }

    if let Some(ref browser_url) = input.browser_url {
        let trimmed_url = browser_url.trim();
        if !trimmed_url.is_empty()
            && !(trimmed_url.starts_with("http://") || trimmed_url.starts_with("https://"))
        {
            return Err("Invalid browser_url (must be empty or start with http:// or https://)".to_string());
        }
    }

    if let Some(ref step) = input.step {
        let next_step = step.trim();
        if !next_step.is_empty() {
            if !job.current_step.is_empty()
                && job.current_step != next_step
                && !job.completed_steps.contains(&job.current_step)
            {
                job.completed_steps.push(job.current_step.clone());
            }
            job.current_step = next_step.to_string();
        }
    }
    if let Some(ref status) = input.status {
        let validated = validate_status(status)?;
        if validated == "released"
            && !job.current_step.is_empty()
            && !job.completed_steps.contains(&job.current_step)
        {
            job.completed_steps.push(job.current_step.clone());
        }
        job.status = validated;
    }
    if let Some(next_action) = input.next_action {
        job.next_action = next_action.trim().to_string();
    }
    if let Some(blocker) = input.blocker {
        job.blocker = blocker.trim().to_string();
    }
    if let Some(version) = input.version {
        let trimmed = version.trim();
        if !trimmed.is_empty() {
            job.version = trimmed.to_string();
        }
    }
    if let Some(browser_url) = input.browser_url {
        job.browser_url = browser_url.trim().to_string();
    }
    if let Some(owner) = input.owner {
        let trimmed = owner.trim();
        if !trimmed.is_empty() {
            job.owner = trimmed.to_string();
        }
    }
    if let Some(evidence) = input.evidence {
        let trimmed = evidence.trim();
        if !trimmed.is_empty() {
            job.evidence.push(trimmed.to_string());
            if job.evidence.len() > MAX_EVIDENCE_ITEMS {
                let drop_count = job.evidence.len() - MAX_EVIDENCE_ITEMS;
                job.evidence.drain(0..drop_count);
            }
        }
    }

    job.updated_at = now_unix_secs();
    job.revision += 1;
    save_job(dir, &job)?;
    Ok(job)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseQaEntry {
    pub key: String,
    pub question: String,
    pub answer: String,
    pub note: String,
    pub updated_at: u64,
}

pub fn qa_dir(release_root: &Path) -> PathBuf {
    release_root
        .parent()
        .unwrap_or(release_root)
        .join("release-qa")
}

pub fn list_qa(release_root: &Path, app: &str) -> Result<Vec<ReleaseQaEntry>, String> {
    let dir = qa_dir(release_root);
    let safe_app = sanitize_id(app)?;
    let path = dir.join(format!("{safe_app}.jsonl"));
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read release QA {}: {e}", path.display()))?;
    let mut map: std::collections::BTreeMap<String, ReleaseQaEntry> = std::collections::BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(key) = extract_json_string_field(trimmed, "key") else {
            continue;
        };
        let question = extract_json_string_field(trimmed, "question").unwrap_or_default();
        let answer = extract_json_string_field(trimmed, "answer").unwrap_or_default();
        let note = extract_json_string_field(trimmed, "note").unwrap_or_default();
        let updated_at = extract_json_u64_field(trimmed, "updated_at").unwrap_or(0);
        map.insert(
            key.clone(),
            ReleaseQaEntry {
                key,
                question,
                answer,
                note,
                updated_at,
            },
        );
    }
    Ok(map.into_values().collect())
}

pub fn save_qa(
    release_root: &Path,
    app: &str,
    key: &str,
    question: &str,
    answer: &str,
    note: &str,
) -> Result<ReleaseQaEntry, String> {
    let dir = qa_dir(release_root);
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create release-qa dir {}: {e}", dir.display()))?;
    crate::restrict_dir_permissions(&dir);
    let safe_app = sanitize_id(app)?;
    let safe_key = sanitize_id(key)?;
    let _lock = acquire_job_lock(&dir, &format!("qa-{safe_app}"))?;

    let mut existing = list_qa(release_root, &safe_app)?;
    let entry = ReleaseQaEntry {
        key: safe_key.clone(),
        question: question.trim().to_string(),
        answer: answer.trim().to_string(),
        note: note.trim().to_string(),
        updated_at: now_unix_secs(),
    };
    if let Some(pos) = existing.iter().position(|e| e.key == safe_key) {
        existing[pos] = entry.clone();
    } else {
        existing.push(entry.clone());
    }

    let target = dir.join(format!("{safe_app}.jsonl"));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".{safe_app}.{}.{nanos}.tmp", std::process::id()));
    let mut buf = String::new();
    for item in &existing {
        buf.push_str(&format!(
            "{{\"key\":{},\"question\":{},\"answer\":{},\"note\":{},\"updated_at\":{}}}\n",
            json_escape(&item.key),
            json_escape(&item.question),
            json_escape(&item.answer),
            json_escape(&item.note),
            item.updated_at
        ));
    }
    fs::write(&tmp, buf.as_bytes())
        .map_err(|e| format!("Failed to write temp QA {}: {e}", tmp.display()))?;
    crate::restrict_file_permissions(&tmp)?;
    fs::rename(&tmp, &target)
        .map_err(|e| format!("Failed to rename QA {}: {e}", target.display()))?;
    Ok(entry)
}

pub fn qa_list_to_json(app: &str, items: &[ReleaseQaEntry]) -> String {
    let mut out = format!("{{\"app\":{},\"count\":{},\"answers\":[", json_escape(app), items.len());
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"key\":{},\"question\":{},\"answer\":{},\"note\":{},\"updated_at\":{}}}",
            json_escape(&item.key),
            json_escape(&item.question),
            json_escape(&item.answer),
            json_escape(&item.note),
            item.updated_at
        ));
    }
    out.push_str("]}");
    out
}

/// Atomically initialize or resume multiple `(app, platform)` release lanes in parallel,
/// assigning each lane its own isolated job revision and browser `session` identifier,
/// with optional compact job views and per-lane fresh chat spawning.
pub fn parallel_plan_with_options(
    dir: &Path,
    targets: &[(String, String)],
    owner: Option<&str>,
    compact: bool,
    spawn_chats: bool,
) -> Result<String, String> {
    if targets.is_empty() {
        return Err("At least one (app, platform) target is required".to_string());
    }

    let lane_results: Vec<Result<String, String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = targets
            .iter()
            .map(|(app, platform)| {
                scope.spawn(move || {
                    let (job, created) = resume_job(dir, app, owner, Some(platform))?;
                    let qa_count = list_qa(dir, app).map(|v| v.len()).unwrap_or(0);
                    let approved_assets = crate::release_assets::list_assets(
                        app,
                        None,
                        Some("approved"),
                        Some(platform),
                    )
                    .map(|v| v.len())
                    .unwrap_or(0);
                    let job_json = if compact {
                        job_to_compact_json(&job)
                    } else {
                        job_to_json(&job)
                    };
                    let handoff_field = if spawn_chats {
                        let handoff = handoff_session_chat(
                            dir,
                            CompactHandoffInput {
                                job_id: Some(job.job_id.clone()),
                                next_slice: Some(job.next_action.clone()),
                                spawn: true,
                                notify: false,
                                ..Default::default()
                            },
                        )?;
                        format!(",\"handoff_chat\":{}", session_handoff_to_json(&handoff))
                    } else {
                        String::new()
                    };
                    Ok(format!(
                        "{{\"job\":{},\"created\":{},\"browser_session\":{},\"qa_count\":{},\"approved_assets\":{}{}}}",
                        job_json,
                        if created { "true" } else { "false" },
                        json_escape(&job.job_id),
                        qa_count,
                        approved_assets,
                        handoff_field
                    ))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("Parallel release lane thread panicked".to_string()))
            })
            .collect()
    });

    let mut lanes = Vec::new();
    let mut error_count = 0usize;
    for res in lane_results {
        match res {
            Ok(json) => lanes.push(json),
            Err(err) => {
                error_count += 1;
                lanes.push(format!("{{\"error\":{}}}", json_escape(&err)));
            }
        }
    }

    Ok(format!(
        "{{\"ok\":{},\"lane_count\":{},\"error_count\":{},\"parallel_mode\":\"session-isolated\",\"compact\":{},\"lanes\":[{}]}}",
        if error_count == 0 { "true" } else { "false" },
        lanes.len(),
        error_count,
        if compact { "true" } else { "false" },
        lanes.join(",")
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkLock {
    pub scope: String,
    pub owner: String,
    pub claimed_at: u64,
    pub expires_at: u64,
    pub note: String,
}

pub fn work_locks_dir(rdir: &Path) -> PathBuf {
    rdir.parent()
        .unwrap_or(rdir)
        .join("work-locks")
}

fn work_lock_to_json(lock: &WorkLock) -> String {
    format!(
        "{{\"scope\":{},\"owner\":{},\"claimed_at\":{},\"expires_at\":{},\"note\":{}}}",
        json_escape(&lock.scope),
        json_escape(&lock.owner),
        lock.claimed_at,
        lock.expires_at,
        json_escape(&lock.note)
    )
}

fn parse_work_lock(raw: &str) -> Result<WorkLock, String> {
    let scope = extract_json_string_field(raw, "scope")
        .ok_or_else(|| "WorkLock missing scope".to_string())?;
    let owner = extract_json_string_field(raw, "owner")
        .ok_or_else(|| "WorkLock missing owner".to_string())?;
    let claimed_at = extract_json_u64_field(raw, "claimed_at").unwrap_or(0);
    let expires_at = extract_json_u64_field(raw, "expires_at").unwrap_or(0);
    let note = extract_json_string_field(raw, "note").unwrap_or_default();
    Ok(WorkLock {
        scope,
        owner,
        claimed_at,
        expires_at,
        note,
    })
}

pub fn claim_work_lock(
    rdir: &Path,
    scope: &str,
    owner: &str,
    ttl_secs: u64,
    force: bool,
    note: &str,
) -> Result<WorkLock, String> {
    let ldir = work_locks_dir(rdir);
    let safe_scope = sanitize_id(scope)?;
    let clean_owner = owner.trim();
    if clean_owner.is_empty() {
        return Err("owner must not be empty".to_string());
    }
    let _guard = acquire_job_lock(&ldir, &safe_scope)?;
    let target = ldir.join(format!("{safe_scope}.json"));
    let now = now_unix_secs();

    if target.exists() {
        if let Ok(raw) = fs::read_to_string(&target) {
            if let Ok(existing) = parse_work_lock(&raw) {
                if existing.expires_at > now && existing.owner != clean_owner && !force {
                    let remaining = existing.expires_at.saturating_sub(now);
                    return Err(format!(
                        "WORK_LOCK_CONFLICT: scope '{}' is already claimed by '{}' ({}s remaining, note='{}'). Wait, coordinate, or pass force=true for intentional handoff.",
                        existing.scope, existing.owner, remaining, existing.note
                    ));
                }
            }
        }
    }

    let ttl = ttl_secs.clamp(10, 86_400);
    let lock = WorkLock {
        scope: safe_scope.clone(),
        owner: clean_owner.to_string(),
        claimed_at: now,
        expires_at: now.saturating_add(ttl),
        note: note.trim().to_string(),
    };
    let tmp = ldir.join(format!("{safe_scope}.json.tmp.{}", std::process::id()));
    fs::write(&tmp, work_lock_to_json(&lock))
        .map_err(|e| format!("Failed to write work lock {}: {e}", tmp.display()))?;
    fs::rename(&tmp, &target)
        .map_err(|e| format!("Failed to commit work lock {}: {e}", target.display()))?;
    Ok(lock)
}

pub fn check_work_lock_conflict(rdir: &Path, scope: &str, owner: &str) -> Result<(), String> {
    let ldir = work_locks_dir(rdir);
    let safe_scope = match sanitize_id(scope) {
        Ok(s) => s,
        Err(_) => return Ok(()),
    };
    let target = ldir.join(format!("{safe_scope}.json"));
    if !target.exists() {
        return Ok(());
    }
    let now = now_unix_secs();
    if let Ok(raw) = fs::read_to_string(&target) {
        if let Ok(existing) = parse_work_lock(&raw) {
            if existing.expires_at > now && existing.owner != owner.trim() {
                let remaining = existing.expires_at.saturating_sub(now);
                return Err(format!(
                    "WORK_LOCK_CONFLICT: scope '{}' is currently locked by '{}' ({}s remaining).",
                    existing.scope, existing.owner, remaining
                ));
            }
        }
    }
    Ok(())
}

pub fn release_work_lock(rdir: &Path, scope: &str, owner: &str, force: bool) -> Result<bool, String> {
    let ldir = work_locks_dir(rdir);
    let safe_scope = sanitize_id(scope)?;
    let _guard = acquire_job_lock(&ldir, &safe_scope)?;
    let target = ldir.join(format!("{safe_scope}.json"));
    if !target.exists() {
        return Ok(false);
    }
    let now = now_unix_secs();
    if let Ok(raw) = fs::read_to_string(&target) {
        if let Ok(existing) = parse_work_lock(&raw) {
            if existing.expires_at > now && existing.owner != owner.trim() && !force {
                return Err(format!(
                    "WORK_LOCK_CONFLICT: cannot release scope '{}' owned by '{}'",
                    existing.scope, existing.owner
                ));
            }
        }
    }
    fs::remove_file(&target)
        .map_err(|e| format!("Failed to remove work lock {}: {e}", target.display()))?;
    Ok(true)
}

pub fn list_work_locks(rdir: &Path) -> Result<Vec<WorkLock>, String> {
    let ldir = work_locks_dir(rdir);
    if !ldir.exists() {
        return Ok(Vec::new());
    }
    let now = now_unix_secs();
    let mut out = Vec::new();
    for entry in fs::read_dir(&ldir).map_err(|e| format!("Failed to read work locks dir: {e}"))? {
        let entry = entry.map_err(|e| format!("Failed to read entry: {e}"))?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(lock) = parse_work_lock(&raw) {
                if lock.expires_at > now {
                    out.push(lock);
                }
            }
        }
    }
    out.sort_by(|a, b| a.scope.cmp(&b.scope));
    Ok(out)
}

pub fn work_locks_to_json(locks: &[WorkLock]) -> String {
    let items: Vec<String> = locks.iter().map(work_lock_to_json).collect();
    format!("{{\"ok\":true,\"count\":{},\"locks\":[{}]}}", locks.len(), items.join(","))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseResumeSchedule {
    pub job_id: String,
    pub app: String,
    pub platform: String,
    pub job_status: String,
    pub scheduled_at: u64,
    pub resume_at: u64,
    pub delay_seconds: u64,
    pub predicted_by: String,
    pub prediction_rationale: String,
    pub reason: String,
    pub check_urls: Vec<String>,
    pub new_chat_prompt: String,
    pub model: String,
    pub launchd_label: String,
    pub plist_path: String,
    pub launchd_status: String,
    pub state: String,
    pub created_conversation_id: String,
    pub last_error: String,
    pub updated_at: u64,
    pub attempt_count: u64,
    pub no_progress_streak: u64,
    pub max_no_progress_attempts: u64,
    pub last_job_revision: u64,
    pub last_progress_signature: String,
    pub progress_detected: bool,
    pub follow_up_items: Vec<String>,
}

#[derive(Debug, Default, Clone)]
pub struct ScheduleResumeInput {
    pub job_id: String,
    pub delay_seconds: Option<u64>,
    pub reason: Option<String>,
    pub check_urls: Vec<String>,
    pub new_chat_prompt: Option<String>,
    pub model: Option<String>,
    pub follow_up_items: Vec<String>,
    pub max_no_progress_attempts: Option<u64>,
    pub force: bool,
}

#[derive(Debug, Clone)]
pub struct FireResumeResult {
    pub job_id: String,
    pub outcome: String,
    pub conversation_id: String,
    pub message: String,
}

pub fn schedules_dir(rdir: &Path) -> PathBuf {
    rdir.parent()
        .unwrap_or(rdir)
        .join("release-schedules")
}

fn schedule_path(rdir: &Path, job_id: &str) -> Result<PathBuf, String> {
    let safe = sanitize_id(job_id)?;
    Ok(schedules_dir(rdir).join(format!("{safe}.json")))
}

pub fn schedule_to_json(s: &ReleaseResumeSchedule) -> String {
    let now = now_unix_secs();
    let remaining_seconds = s.resume_at.saturating_sub(now);
    format!(
        "{{\"job_id\":{},\"app\":{},\"platform\":{},\"job_status\":{},\"scheduled_at\":{},\"resume_at\":{},\"delay_seconds\":{},\"remaining_seconds\":{},\"predicted_by\":{},\"prediction_rationale\":{},\"reason\":{},\"check_urls\":{},\"new_chat_prompt\":{},\"model\":{},\"launchd_label\":{},\"plist_path\":{},\"launchd_status\":{},\"state\":{},\"created_conversation_id\":{},\"last_error\":{},\"updated_at\":{},\"attempt_count\":{},\"no_progress_streak\":{},\"max_no_progress_attempts\":{},\"last_job_revision\":{},\"last_progress_signature\":{},\"progress_detected\":{},\"follow_up_items\":{}}}",
        json_escape(&s.job_id),
        json_escape(&s.app),
        json_escape(&s.platform),
        json_escape(&s.job_status),
        s.scheduled_at,
        s.resume_at,
        s.delay_seconds,
        remaining_seconds,
        json_escape(&s.predicted_by),
        json_escape(&s.prediction_rationale),
        json_escape(&s.reason),
        string_array_to_json(&s.check_urls),
        json_escape(&s.new_chat_prompt),
        json_escape(&s.model),
        json_escape(&s.launchd_label),
        json_escape(&s.plist_path),
        json_escape(&s.launchd_status),
        json_escape(&s.state),
        json_escape(&s.created_conversation_id),
        json_escape(&s.last_error),
        s.updated_at,
        s.attempt_count,
        s.no_progress_streak,
        s.max_no_progress_attempts,
        s.last_job_revision,
        json_escape(&s.last_progress_signature),
        if s.progress_detected { "true" } else { "false" },
        string_array_to_json(&s.follow_up_items)
    )
}

pub fn schedules_to_json(items: &[ReleaseResumeSchedule]) -> String {
    let body: Vec<String> = items.iter().map(schedule_to_json).collect();
    format!("{{\"ok\":true,\"count\":{},\"schedules\":[{}]}}", items.len(), body.join(","))
}

fn parse_schedule_json(raw: &str) -> Result<ReleaseResumeSchedule, String> {
    let job_id = extract_json_string_field(raw, "job_id")
        .ok_or_else(|| "ReleaseResumeSchedule missing job_id".to_string())?;
    Ok(ReleaseResumeSchedule {
        app: extract_json_string_field(raw, "app").unwrap_or_else(|| job_id.clone()),
        platform: extract_json_string_field(raw, "platform").unwrap_or_else(|| "ios".to_string()),
        job_status: extract_json_string_field(raw, "job_status").unwrap_or_default(),
        scheduled_at: extract_json_u64_field(raw, "scheduled_at").unwrap_or(0),
        resume_at: extract_json_u64_field(raw, "resume_at").unwrap_or(0),
        delay_seconds: extract_json_u64_field(raw, "delay_seconds").unwrap_or(0),
        predicted_by: extract_json_string_field(raw, "predicted_by").unwrap_or_default(),
        prediction_rationale: extract_json_string_field(raw, "prediction_rationale").unwrap_or_default(),
        reason: extract_json_string_field(raw, "reason").unwrap_or_default(),
        check_urls: extract_json_string_array(raw, "check_urls"),
        new_chat_prompt: extract_json_string_field(raw, "new_chat_prompt").unwrap_or_default(),
        model: extract_json_string_field(raw, "model").unwrap_or_else(|| "flash".to_string()),
        launchd_label: extract_json_string_field(raw, "launchd_label").unwrap_or_default(),
        plist_path: extract_json_string_field(raw, "plist_path").unwrap_or_default(),
        launchd_status: extract_json_string_field(raw, "launchd_status").unwrap_or_default(),
        state: extract_json_string_field(raw, "state").unwrap_or_else(|| "scheduled".to_string()),
        created_conversation_id: extract_json_string_field(raw, "created_conversation_id").unwrap_or_default(),
        last_error: extract_json_string_field(raw, "last_error").unwrap_or_default(),
        updated_at: extract_json_u64_field(raw, "updated_at").unwrap_or(0),
        attempt_count: extract_json_u64_field(raw, "attempt_count").unwrap_or(1),
        no_progress_streak: extract_json_u64_field(raw, "no_progress_streak").unwrap_or(0),
        max_no_progress_attempts: extract_json_u64_field(raw, "max_no_progress_attempts")
            .filter(|&v| v > 0)
            .unwrap_or(3),
        last_job_revision: extract_json_u64_field(raw, "last_job_revision").unwrap_or(0),
        last_progress_signature: extract_json_string_field(raw, "last_progress_signature")
            .unwrap_or_default(),
        progress_detected: extract_json_bool_field(raw, "progress_detected").unwrap_or(true),
        follow_up_items: extract_json_string_array(raw, "follow_up_items"),
        job_id,
    })
}

fn save_schedule(rdir: &Path, sched: &ReleaseResumeSchedule) -> Result<(), String> {
    let dir = schedules_dir(rdir);
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create schedules dir {}: {e}", dir.display()))?;
    crate::restrict_dir_permissions(&dir);
    let target = schedule_path(rdir, &sched.job_id)?;
    let safe = sanitize_id(&sched.job_id)?;
    let tmp = dir.join(format!(".{safe}.tmp.{}", std::process::id()));
    fs::write(&tmp, schedule_to_json(sched))
        .map_err(|e| format!("Failed to write schedule temp file {}: {e}", tmp.display()))?;
    let _ = crate::restrict_file_permissions(&tmp);
    fs::rename(&tmp, &target)
        .map_err(|e| format!("Failed to commit schedule {}: {e}", target.display()))?;
    Ok(())
}

pub fn load_schedule(rdir: &Path, job_id: &str) -> Result<Option<ReleaseResumeSchedule>, String> {
    let path = schedule_path(rdir, job_id)?;
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read schedule {}: {e}", path.display()))?;
    parse_schedule_json(&raw).map(Some)
}

pub fn list_resume_schedules(rdir: &Path) -> Result<Vec<ReleaseResumeSchedule>, String> {
    let dir = schedules_dir(rdir);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let entries = fs::read_dir(&dir)
        .map_err(|e| format!("Failed to read schedules dir {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(item) = parse_schedule_json(&raw) {
                out.push(item);
            }
        }
    }
    out.sort_by(|a, b| a.resume_at.cmp(&b.resume_at).then_with(|| a.job_id.cmp(&b.job_id)));
    Ok(out)
}

const DEFAULT_MAX_NO_PROGRESS_ATTEMPTS: u64 = 3;
const MAX_BACKOFF_DELAY_SECONDS: u64 = 259_200; // 72h (3 days)

fn progress_signature(job: &ReleaseJob) -> String {
    format!(
        "{}|{}|{}|{}",
        job.status.trim(),
        job.current_step.trim(),
        job.evidence.len(),
        job.next_action.trim()
    )
}

fn extract_explicit_wait_hint(combined: &str) -> Option<(u64, String)> {
    if combined.contains("2-3일")
        || combined.contains("2~3일")
        || combined.contains("2-3 days")
        || combined.contains("2~3 days")
        || combined.contains("2 to 3 days")
    {
        return Some((
            216_000,
            "Explicit 2-3 day wait hint predicted at 60h (2.5 days, 216000s)".to_string(),
        ));
    }
    if combined.contains("3일") || combined.contains("3 days") || combined.contains("72시간") || combined.contains("72h") {
        return Some((
            259_200,
            "Explicit 3-day wait hint predicted at 72h (259200s)".to_string(),
        ));
    }
    if combined.contains("2일") || combined.contains("2 days") || combined.contains("48시간") || combined.contains("48h") {
        return Some((
            172_800,
            "Explicit 2-day wait hint predicted at 48h (172800s)".to_string(),
        ));
    }
    if combined.contains("1일") || combined.contains("1 day") || combined.contains("24시간") || combined.contains("24h") {
        return Some((
            86_400,
            "Explicit 1-day wait hint predicted at 24h (86400s)".to_string(),
        ));
    }
    None
}

/// Predicts an appropriate wait duration (in seconds) and human-readable rationale
/// based on platform, job status, current step, blocker, and target URLs.
pub fn predict_resume_delay(
    job: &ReleaseJob,
    reason_hint: Option<&str>,
    check_urls: &[String],
) -> (u64, String) {
    let combined = format!(
        "{} {} {} {} {} {}",
        job.current_step,
        job.next_action,
        job.blocker,
        job.browser_url,
        reason_hint.unwrap_or_default(),
        check_urls.join(" ")
    )
    .to_ascii_lowercase();

    if let Some(explicit) = extract_explicit_wait_hint(&combined) {
        return explicit;
    }

    let is_reply_wait = combined.contains("kmong")
        || combined.contains("seller")
        || combined.contains("reply")
        || combined.contains("답장")
        || combined.contains("문의");

    match job.platform.as_str() {
        "android" => {
            if is_reply_wait && job.status != "submitted" {
                (
                    7200,
                    "Android seller/tester reply check predicted at 2h (7200s)".to_string(),
                )
            } else if (combined.contains("opt-in")
                || combined.contains("apps/testing")
                || combined.contains("internal")
                || combined.contains("내부 테스트"))
                && !combined.contains("production")
                && !combined.contains("프로덕션")
            {
                (
                    14400,
                    "Google Play Console review & opt-in propagation predicted at 4h (14400s)"
                        .to_string(),
                )
            } else if job.status == "submitted"
                || combined.contains("production")
                || combined.contains("프로덕션")
                || combined.contains("closed")
                || combined.contains("비공개")
                || combined.contains("review")
                || combined.contains("심사")
                || combined.contains("play.google.com")
            {
                (
                    172_800,
                    "Google Play store/closed-testing review predicted at 48h (2 days, 172800s)"
                        .to_string(),
                )
            } else {
                (
                    7200,
                    "Android blocked/waiting checkpoint recheck predicted at 2h (7200s)".to_string(),
                )
            }
        }
        "ios" | "macos" => {
            if job.status == "submitted"
                || combined.contains("review")
                || combined.contains("심사")
                || combined.contains("appstoreconnect")
                || combined.contains("testflight")
            {
                if job.platform == "macos"
                    || combined.contains("mas")
                    || combined.contains("first")
                    || combined.contains("신규")
                {
                    (
                        172_800,
                        "Apple Mac App Store / first review predicted at 48h (2 days, 172800s)"
                            .to_string(),
                    )
                } else {
                    (
                        86_400,
                        "Apple App Store / TestFlight review predicted at 24h (1 day, 86400s)"
                            .to_string(),
                    )
                }
            } else {
                (
                    10800,
                    "Apple release waiting/reply recheck predicted at 3h (10800s)".to_string(),
                )
            }
        }
        "steam" => {
            if job.status == "submitted" || combined.contains("review") || combined.contains("심사") {
                (
                    172_800,
                    "Steamworks store/build review predicted at 48h (2 days, 172800s)".to_string(),
                )
            } else {
                (
                    14400,
                    "Steam release recheck predicted at 4h (14400s)".to_string(),
                )
            }
        }
        _ => (
            10800,
            "Default release review/reply recheck predicted at 3h (10800s)".to_string(),
        ),
    }
}

pub fn build_default_resume_prompt(
    job: &ReleaseJob,
    reason: &str,
    check_urls: &[String],
    attempt_count: u64,
    no_progress_streak: u64,
    max_no_progress_attempts: u64,
    follow_up_items: &[String],
) -> String {
    let mut urls = Vec::new();
    if !job.browser_url.trim().is_empty() {
        urls.push(job.browser_url.trim().to_string());
    }
    for u in check_urls {
        let trimmed = u.trim();
        if !trimmed.is_empty() && !urls.iter().any(|x| x == trimmed) {
            urls.push(trimmed.to_string());
        }
    }
    let urls_section = if urls.is_empty() {
        "(없음)".to_string()
    } else {
        urls.join(", ")
    };
    let followup_section = if follow_up_items.is_empty() {
        String::new()
    } else {
        let lines: Vec<String> = follow_up_items
            .iter()
            .enumerate()
            .map(|(idx, item)| format!("  - [{}] {}", idx + 1, item))
            .collect();
        format!("\n다음에 다시 확인할 항목:\n{}\n", lines.join("\n"))
    };
    format!(
        "[M-Oasis 자동 재개 #{attempt_count}] 릴리즈 작업 `{}` (app: {}, platform: {}, version: {})의 대기 시간이 종료되었습니다.\n\n\
        대기 사유: {}\n\
        재개 회차: {}회차 (연속 무진전: {}/{})\n\
        이전 단계: {}\n\
        다음 할 일: {}\n\
        확인 대상 URL: {}\n{}\n\
        1. 먼저 `moasis_release_resume(job_id_or_app=\"{}\", compact=true)`를 호출해 최신 체크포인트 요약만 가볍게 불러오세요.\n\
        2. 위 확인 대상 URL(옵트인 링크, Play Console / App Store Connect / Steamworks / 크몽 답장 등)과 확인 항목의 통과/활성화/답장 여부를 확인하세요 (브라우저는 스크린샷 대신 `threef_aria`/`pw_aria`만 사용).\n\
        3. 결과에 따라 분기하세요:\n\
           - 최종 완료됨: `moasis_release_checkpoint(status=\"released\")`로 완료 처리하세요.\n\
           - 진전이 있었고 후속 작업/대기가 남음(예: 다음 트랙 제출, 부분 항목 완료, 새 답장 수신): `moasis_release_checkpoint`로 새 단계/증거를 기록한 뒤, 남은 `follow_up_items`와 함께 `moasis_release_schedule_resume`로 다음 재확인 예약을 걸거나 즉시 이어갈 단계라면 `moasis_session_handoff`로 가볍게 다음 채팅으로 넘기세요.\n\
           - 진전이 전혀 없음: 아직 정상 대기 범위라면 증거를 남기고 백오프 재예약하세요(연속 {}회 무진전 시 무의미한 루프 방지를 위해 자동 중단됩니다). 막혀 있으면 `status=\"waiting_user\"` 또는 `\"blocked\"`로 보고하세요.",
        job.job_id,
        job.app,
        job.platform,
        job.version,
        if reason.trim().is_empty() { "검토/답장 대기" } else { reason.trim() },
        attempt_count,
        no_progress_streak,
        max_no_progress_attempts,
        job.current_step,
        job.next_action,
        urls_section,
        followup_section,
        job.job_id,
        max_no_progress_attempts
    )
}

fn launchd_disabled() -> bool {
    cfg!(test)
        || std::env::var("MOASIS_DISABLE_LAUNCHD")
            .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
            .unwrap_or(false)
}

fn current_uid() -> String {
    let out = std::process::Command::new("id").arg("-u").output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => "501".to_string(),
    }
}

fn xml_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn unix_to_local_calendar(ts: u64) -> Result<(u32, u32, u32, u32), String> {
    let out = std::process::Command::new("date")
        .args(["-r", &ts.to_string(), "+%m %d %H %M"])
        .output()
        .map_err(|e| format!("Failed to run date -r: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "date -r failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let parts: Vec<u32> = text
        .split_whitespace()
        .filter_map(|p| p.parse::<u32>().ok())
        .collect();
    if parts.len() != 4 {
        return Err(format!("Unexpected date output: '{text}'"));
    }
    Ok((parts[0], parts[1], parts[2], parts[3]))
}

fn install_launchd_resume_agent(label: &str, plist_path: &Path, job_id: &str, resume_at: u64) -> Result<String, String> {
    if launchd_disabled() {
        return Ok("skipped_in_test".to_string());
    }
    let (month, day, hour, minute) = unix_to_local_calendar(resume_at)?;
    let exe_path = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            crate::user_home_dir()
                .join(".local")
                .join("bin")
                .join("moasis")
                .to_string_lossy()
                .to_string()
        });
    let log_dir = crate::user_home_dir().join(".local").join("share").join("moasis").join("logs");
    let _ = fs::create_dir_all(&log_dir);
    let stdout_log = log_dir.join(format!("resume-{job_id}.log"));
    let stderr_log = log_dir.join(format!("resume-{job_id}.err.log"));

    if let Some(parent) = plist_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create LaunchAgents dir: {e}"))?;
    }

    let uid = current_uid();
    let domain_target = format!("gui/{uid}");
    let _ = std::process::Command::new("launchctl")
        .args(["bootout", &domain_target, &plist_path.to_string_lossy()])
        .output();

    let plist_body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
  <key>Label</key>\n\
  <string>{}</string>\n\
  <key>ProgramArguments</key>\n\
  <array>\n\
    <string>{}</string>\n\
    <string>release</string>\n\
    <string>fire-resume</string>\n\
    <string>--job-id</string>\n\
    <string>{}</string>\n\
  </array>\n\
  <key>StartCalendarInterval</key>\n\
  <dict>\n\
    <key>Month</key>\n\
    <integer>{}</integer>\n\
    <key>Day</key>\n\
    <integer>{}</integer>\n\
    <key>Hour</key>\n\
    <integer>{}</integer>\n\
    <key>Minute</key>\n\
    <integer>{}</integer>\n\
  </dict>\n\
  <key>StandardOutPath</key>\n\
  <string>{}</string>\n\
  <key>StandardErrorPath</key>\n\
  <string>{}</string>\n\
</dict>\n\
</plist>\n",
        xml_escape(label),
        xml_escape(&exe_path),
        xml_escape(job_id),
        month,
        day,
        hour,
        minute,
        xml_escape(&stdout_log.to_string_lossy()),
        xml_escape(&stderr_log.to_string_lossy()),
    );

    fs::write(plist_path, plist_body)
        .map_err(|e| format!("Failed to write plist {}: {e}", plist_path.display()))?;

    let boot = std::process::Command::new("launchctl")
        .args(["bootstrap", &domain_target, &plist_path.to_string_lossy()])
        .output()
        .map_err(|e| format!("Failed to run launchctl bootstrap: {e}"))?;
    if !boot.status.success() {
        let err = String::from_utf8_lossy(&boot.stderr).trim().to_string();
        return Ok(format!("bootstrap_warning: {err}"));
    }
    Ok(format!("bootstrapped ({month:02}-{day:02} {hour:02}:{minute:02})"))
}

fn uninstall_launchd_resume_agent(plist_path: &Path) {
    if launchd_disabled() {
        return;
    }
    let uid = current_uid();
    let domain_target = format!("gui/{uid}");
    let _ = std::process::Command::new("launchctl")
        .args(["bootout", &domain_target, &plist_path.to_string_lossy()])
        .output();
    let _ = fs::remove_file(plist_path);
}

pub fn schedule_resume(rdir: &Path, input: ScheduleResumeInput) -> Result<ReleaseResumeSchedule, String> {
    let safe_id = sanitize_id(&input.job_id)?;
    let _lock = acquire_job_lock(rdir, &safe_id)?;
    let mut job = load_job(rdir, &safe_id)?
        .ok_or_else(|| format!("Release job '{}' not found", safe_id))?;
    if job.status == "released" {
        return Err(format!("Cannot schedule resume for already released job '{}'", safe_id));
    }

    let now = now_unix_secs();
    let prev_sched = load_schedule(rdir, &safe_id)?;
    let current_signature = progress_signature(&job);

    let (attempt_count, progress_detected, no_progress_streak) = match prev_sched.as_ref() {
        Some(prev)
            if prev.state != "cancelled" && prev.state != "completed_released" =>
        {
            let next_attempt = prev.attempt_count.saturating_add(1).max(1);
            let progressed = if prev.last_progress_signature.is_empty() {
                job.revision > prev.last_job_revision
            } else {
                job.revision > prev.last_job_revision
                    && current_signature != prev.last_progress_signature
            };
            let next_streak = if progressed {
                0
            } else {
                prev.no_progress_streak.saturating_add(1)
            };
            (next_attempt, progressed, next_streak)
        }
        _ => (1, true, 0),
    };

    let max_no_progress_attempts = input
        .max_no_progress_attempts
        .filter(|&v| v > 0)
        .or_else(|| {
            prev_sched
                .as_ref()
                .map(|s| s.max_no_progress_attempts)
                .filter(|&v| v > 0)
        })
        .unwrap_or(DEFAULT_MAX_NO_PROGRESS_ATTEMPTS);

    if !input.force && !progress_detected && no_progress_streak >= max_no_progress_attempts {
        if let Some(mut paused) = prev_sched {
            if !paused.plist_path.is_empty() {
                uninstall_launchd_resume_agent(Path::new(&paused.plist_path));
            }
            paused.state = "paused_no_progress".to_string();
            paused.launchd_status = "uninstalled (paused_no_progress)".to_string();
            paused.no_progress_streak = no_progress_streak;
            paused.progress_detected = false;
            paused.last_error = format!(
                "Loop guard triggered after {} consecutive checks with no progress",
                no_progress_streak
            );
            paused.updated_at = now;
            let _ = save_schedule(rdir, &paused);
        }
        return Err(format!(
            "LOOP_GUARD_BLOCKED: No progress detected across {} consecutive checks for '{}' (revision={}, step='{}', status='{}'). Record new progress via moasis_release_checkpoint, escalate to status='waiting_user', or pass force=true to override.",
            no_progress_streak, safe_id, job.revision, job.current_step, job.status
        ));
    }

    let follow_up_items: Vec<String> = if !input.follow_up_items.is_empty() {
        input
            .follow_up_items
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        prev_sched
            .as_ref()
            .map(|s| s.follow_up_items.clone())
            .unwrap_or_default()
    };

    let (delay_seconds, predicted_by, prediction_rationale) = match input.delay_seconds {
        Some(secs) if secs > 0 => (
            secs,
            "explicit".to_string(),
            format!("Explicit delay of {secs}s requested by caller"),
        ),
        _ => {
            let (base_secs, mut rationale) =
                predict_resume_delay(&job, input.reason.as_deref(), &input.check_urls);
            let final_secs = if !progress_detected && no_progress_streak > 0 {
                let multiplier = 2u64.saturating_pow(no_progress_streak.min(3) as u32);
                let backed_off = base_secs
                    .saturating_mul(multiplier)
                    .min(MAX_BACKOFF_DELAY_SECONDS);
                rationale = format!(
                    "{rationale} (backoff x{multiplier} -> {backed_off}s for no_progress_streak={no_progress_streak})"
                );
                backed_off
            } else {
                base_secs
            };
            (final_secs, "auto_heuristic".to_string(), rationale)
        }
    };
    let resume_at = now.saturating_add(delay_seconds);
    let reason = input
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| prediction_rationale.clone());

    let new_chat_prompt = input
        .new_chat_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            build_default_resume_prompt(
                &job,
                &reason,
                &input.check_urls,
                attempt_count,
                no_progress_streak,
                max_no_progress_attempts,
                &follow_up_items,
            )
        });

    let model = input
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("flash")
        .to_string();

    let launchd_label = format!("com.moasis.release.resume.{safe_id}");
    let plist_path = crate::user_home_dir()
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{launchd_label}.plist"));

    let launchd_status = install_launchd_resume_agent(&launchd_label, &plist_path, &safe_id, resume_at)?;

    job.resume_at = resume_at;
    job.resume_reason = reason.clone();
    job.updated_at = now;
    save_job(rdir, &job)?;

    let sched = ReleaseResumeSchedule {
        job_id: safe_id,
        app: job.app.clone(),
        platform: job.platform.clone(),
        job_status: job.status.clone(),
        scheduled_at: now,
        resume_at,
        delay_seconds,
        predicted_by,
        prediction_rationale,
        reason,
        check_urls: input.check_urls,
        new_chat_prompt,
        model,
        launchd_label,
        plist_path: plist_path.to_string_lossy().to_string(),
        launchd_status,
        state: "scheduled".to_string(),
        created_conversation_id: String::new(),
        last_error: String::new(),
        updated_at: now,
        attempt_count,
        no_progress_streak,
        max_no_progress_attempts,
        last_job_revision: job.revision,
        last_progress_signature: current_signature,
        progress_detected,
        follow_up_items,
    };
    save_schedule(rdir, &sched)?;
    Ok(sched)
}

pub fn cancel_resume_schedule(
    rdir: &Path,
    job_id: &str,
    final_state: &str,
) -> Result<Option<ReleaseResumeSchedule>, String> {
    let safe_id = sanitize_id(job_id)?;
    let Some(mut sched) = load_schedule(rdir, &safe_id)? else {
        return Ok(None);
    };
    if !sched.plist_path.is_empty() {
        uninstall_launchd_resume_agent(Path::new(&sched.plist_path));
    }
    sched.state = final_state.to_string();
    sched.launchd_status = format!("uninstalled ({final_state})");
    sched.updated_at = now_unix_secs();
    save_schedule(rdir, &sched)?;

    if let Ok(Some(mut job)) = load_job(rdir, &safe_id) {
        if job.resume_at != 0 {
            job.resume_at = 0;
            job.resume_reason.clear();
            job.updated_at = now_unix_secs();
            let _ = save_job(rdir, &job);
        }
    }
    Ok(Some(sched))
}

pub(crate) fn is_pid_alive(pid: u64) -> bool {
    if pid == 0 {
        return false;
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub(crate) fn discover_antigravity_ls() -> Result<(String, String), String> {
    if let (Ok(addr), Ok(token)) = (
        std::env::var("ANTIGRAVITY_LS_ADDRESS"),
        std::env::var("ANTIGRAVITY_CSRF_TOKEN"),
    ) {
        if !addr.trim().is_empty() && !token.trim().is_empty() {
            return Ok((addr.trim().to_string(), token.trim().to_string()));
        }
    }

    let app_data = std::env::var("ANTIGRAVITY_APP_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| crate::user_home_dir().join(".gemini").join("antigravity"));
    let daemon_dir = app_data.join("daemon");
    if !daemon_dir.exists() {
        return Err(format!(
            "Antigravity daemon dir not found at {}",
            daemon_dir.display()
        ));
    }

    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let entries = fs::read_dir(&daemon_dir)
        .map_err(|e| format!("Failed to read daemon dir {}: {e}", daemon_dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or_default();
        if !name.starts_with("hub_") || !name.ends_with(".json") {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        candidates.push((mtime, path));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));

    for (_, path) in candidates {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let pid = extract_json_u64_field(&raw, "pid").unwrap_or(0);
        let port = extract_json_u64_field(&raw, "httpPort").unwrap_or(0);
        let token = extract_json_string_field(&raw, "csrfToken").unwrap_or_default();
        if port > 0 && !token.is_empty() && is_pid_alive(pid) {
            return Ok((format!("127.0.0.1:{port}"), token));
        }
    }

    Err("No live Antigravity language_server daemon found in ~/.gemini/antigravity/daemon".to_string())
}

pub(crate) fn create_antigravity_conversation(
    ls_address: &str,
    csrf_token: &str,
    title: &str,
    model: &str,
    tags: &[String],
    prompt: &str,
) -> Result<String, String> {
    let project_field = std::env::var("ANTIGRAVITY_PROJECT_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|pid| format!(",\"projectId\":{}", json_escape(&pid)))
        .unwrap_or_default();
    let body = format!(
        "{{\"title\":{},\"model\":{},\"tags\":{}{},\"prompt\":[{{\"text\":{}}}]}}",
        json_escape(title),
        json_escape(model),
        string_array_to_json(tags),
        project_field,
        json_escape(prompt)
    );
    let url = format!("http://{ls_address}/product.v1.ConversationService/CreateConversation");
    let out = std::process::Command::new("curl")
        .args([
            "-sS",
            "-m",
            "15",
            "-X",
            "POST",
            &url,
            "-H",
            "Content-Type: application/json",
            "-H",
            "Connect-Protocol-Version: 1",
            "-H",
            &format!("x-antigravity-csrf-token: {csrf_token}"),
            "-d",
            &body,
        ])
        .output()
        .map_err(|e| format!("Failed to invoke curl for CreateConversation: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "CreateConversation curl failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let resp = String::from_utf8_lossy(&out.stdout).to_string();
    let conv_id = extract_json_string_field(&resp, "id").unwrap_or_default();
    if conv_id.is_empty() {
        return Err(format!("CreateConversation unexpected response: {resp}"));
    }
    Ok(conv_id)
}

pub(crate) fn send_macos_notification(title: &str, body: &str) {
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        body.replace('\\', "\\\\").replace('"', "\\\""),
        title.replace('\\', "\\\\").replace('"', "\\\"")
    );
    let _ = std::process::Command::new("osascript")
        .args(["-e", &script])
        .output();
}

pub fn find_waiting_user_job_for_handoff(
    rdir: &Path,
    job_id: Option<&str>,
    url_hint: Option<&str>,
) -> Option<ReleaseJob> {
    if let Some(jid) = job_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(Some(job)) = load_job(rdir, jid) {
            if job.status == "waiting_user" {
                return Some(job);
            }
        }
    }
    let waiting = list_jobs(rdir, None, Some("waiting_user")).ok()?;
    if waiting.is_empty() {
        return None;
    }
    if let Some(hint) = url_hint.map(str::trim).filter(|s| !s.is_empty()) {
        let hint_host = hint
            .strip_prefix("https://")
            .or_else(|| hint.strip_prefix("http://"))
            .and_then(|rest| rest.split('/').next())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !hint_host.is_empty() {
            if let Some(matched) = waiting.iter().find(|j| {
                !j.browser_url.is_empty() && j.browser_url.to_ascii_lowercase().contains(&hint_host)
            }) {
                return Some(matched.clone());
            }
        }
    }
    if waiting.len() == 1 {
        return waiting.into_iter().next();
    }
    waiting.into_iter().find(|j| {
        let text = format!("{} {}", j.blocker, j.next_action).to_ascii_lowercase();
        ["login", "2fa", "auth", "account", "로그인", "인증", "계정"]
            .iter()
            .any(|k| text.contains(k))
    })
}

pub fn mark_job_resumed_after_login(
    rdir: &Path,
    job_id: &str,
    evidence: &str,
) -> Result<ReleaseJob, String> {
    let safe_id = sanitize_id(job_id)?;
    let _lock = acquire_job_lock(rdir, &safe_id)?;
    let mut job = load_job(rdir, &safe_id)?
        .ok_or_else(|| format!("Release job '{}' not found", safe_id))?;
    if job.status == "waiting_user" || job.status == "blocked" {
        job.status = "in_progress".to_string();
        job.blocker.clear();
    }
    let trimmed_ev = evidence.trim();
    if !trimmed_ev.is_empty() {
        job.evidence.push(trimmed_ev.to_string());
        if job.evidence.len() > MAX_EVIDENCE_ITEMS {
            let overflow = job.evidence.len() - MAX_EVIDENCE_ITEMS;
            job.evidence.drain(0..overflow);
        }
    }
    job.updated_at = now_unix_secs();
    job.revision = job.revision.saturating_add(1);
    save_job(rdir, &job)?;
    Ok(job)
}

#[derive(Debug, Default, Clone)]
pub struct CompactHandoffInput {
    pub job_id: Option<String>,
    pub title: Option<String>,
    pub goal: Option<String>,
    pub completed: Option<String>,
    pub next_slice: Option<String>,
    pub check_urls: Vec<String>,
    pub files: Vec<String>,
    pub notes: Option<String>,
    pub model: Option<String>,
    pub tags: Vec<String>,
    pub spawn: bool,
    pub notify: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHandoffResult {
    pub ok: bool,
    pub spawned: bool,
    pub conversation_id: String,
    pub title: String,
    pub model: String,
    pub job_id: String,
    pub tags: Vec<String>,
    pub prompt_chars: usize,
    pub estimated_tokens: usize,
    pub compact_prompt: String,
    pub fallback_reason: String,
}

pub fn resolve_handoff_model(explicit: Option<&str>) -> String {
    if let Some(m) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return m.to_string();
    }
    for key in ["MOASIS_HANDOFF_MODEL", "ANTIGRAVITY_MODEL"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "flash".to_string()
}

fn push_unique(vec: &mut Vec<String>, candidate: &str) {
    let trimmed = candidate.trim();
    if !trimmed.is_empty() && !vec.iter().any(|x| x == trimmed) {
        vec.push(trimmed.to_string());
    }
}

/// Build a bounded, token-minimal handoff prompt for starting a fresh AI chat on the next slice.
pub fn build_compact_handoff_prompt(
    job: Option<&ReleaseJob>,
    input: &CompactHandoffInput,
) -> (String, String) {
    let next_slice_raw = input
        .next_slice
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            job.map(|j| j.next_action.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "Continue next release/work slice".to_string());

    let title = input
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_utf8(s, 96))
        .unwrap_or_else(|| match job {
            Some(j) => format!(
                "[M-Oasis Slice] {} ({}) · {}",
                j.app,
                j.platform,
                truncate_utf8(&next_slice_raw, 42)
            ),
            None => match input.goal.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(g) => format!("[M-Oasis Slice] {}", truncate_utf8(g, 56)),
                None => format!("[M-Oasis Slice] {}", truncate_utf8(&next_slice_raw, 56)),
            },
        });

    let mut lines = Vec::new();
    lines.push(format!("[M-Oasis Compact Handoff] {title}"));

    if let Some(j) = job {
        let ver = if j.version.trim().is_empty() {
            "-"
        } else {
            j.version.trim()
        };
        lines.push(format!(
            "Job: {} | app={} | platform={} | ver={} | rev={} | status={} | step={}",
            j.job_id, j.app, j.platform, ver, j.revision, j.status, j.current_step
        ));
        if !j.completed_steps.is_empty() {
            let start = j.completed_steps.len().saturating_sub(3);
            lines.push(format!(
                "DoneSteps({}): {}",
                j.completed_steps.len(),
                j.completed_steps[start..].join(" -> ")
            ));
        }
        if !j.evidence.is_empty() {
            let start = j.evidence.len().saturating_sub(2);
            let ev: Vec<String> = j.evidence[start..]
                .iter()
                .map(|s| truncate_utf8(s, 140))
                .collect();
            lines.push(format!("RecentEvidence: {}", ev.join(" | ")));
        }
        if !j.blocker.trim().is_empty() {
            lines.push(format!("Blocker: {}", truncate_utf8(&j.blocker, 220)));
        }
    }

    if let Some(goal) = input.goal.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!("Goal: {}", truncate_utf8(goal, 260)));
    }
    if let Some(completed) = input
        .completed
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("Completed: {}", truncate_utf8(completed, 360)));
    }
    lines.push(format!("NextSlice: {}", truncate_utf8(&next_slice_raw, 360)));

    let mut urls = Vec::new();
    if let Some(j) = job {
        push_unique(&mut urls, &j.browser_url);
    }
    for u in &input.check_urls {
        push_unique(&mut urls, u);
    }
    if !urls.is_empty() {
        let bounded: Vec<String> = urls.into_iter().take(4).collect();
        lines.push(format!("URLs: {}", bounded.join(", ")));
    }

    let mut files = Vec::new();
    for f in &input.files {
        push_unique(&mut files, f);
    }
    if !files.is_empty() {
        let bounded: Vec<String> = files.into_iter().take(8).collect();
        lines.push(format!("Files: {}", bounded.join(", ")));
    }

    if let Some(notes) = input.notes.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!("Notes: {}", truncate_utf8(notes, 320)));
    }

    lines.push(String::new());
    lines.push("Session Token-Guard Protocol:".to_string());
    if let Some(j) = job {
        lines.push(format!(
            "1) Call `moasis_release_resume(job_id_or_app=\"{}\", compact=true)` first instead of re-reading logs.",
            j.job_id
        ));
    } else {
        lines.push("1) Start directly on NextSlice without re-reading unrelated history.".to_string());
    }
    lines.push("2) Browser: use `threef_aria` / `pw_aria` (never screenshots). Code: use `rg` + targeted line reads.".to_string());
    lines.push("3) Cap this chat at <=15 tool calls; on completion or phase change, checkpoint and hand off via `moasis_session_handoff` (or `handoff_new_chat=true`).".to_string());

    let prompt = truncate_utf8(&lines.join("\n"), 2400);
    (title, prompt)
}

pub fn session_handoff_to_json(res: &SessionHandoffResult) -> String {
    format!(
        "{{\"ok\":{},\"spawned\":{},\"conversation_id\":{},\"title\":{},\"model\":{},\"job_id\":{},\"tags\":{},\"prompt_chars\":{},\"estimated_tokens\":{},\"compact_prompt\":{},\"fallback_reason\":{}}}",
        if res.ok { "true" } else { "false" },
        if res.spawned { "true" } else { "false" },
        json_escape(&res.conversation_id),
        json_escape(&res.title),
        json_escape(&res.model),
        json_escape(&res.job_id),
        string_array_to_json(&res.tags),
        res.prompt_chars,
        res.estimated_tokens,
        json_escape(&res.compact_prompt),
        json_escape(&res.fallback_reason)
    )
}

fn append_handoff_log(rdir: &Path, res: &SessionHandoffResult) {
    let root = rdir.parent().unwrap_or(rdir);
    if fs::create_dir_all(root).is_err() {
        return;
    }
    crate::restrict_dir_permissions(root);
    let log_path = root.join("session-handoffs.jsonl");
    let entry = format!(
        "{{\"ts\":{},\"job_id\":{},\"title\":{},\"model\":{},\"spawned\":{},\"conversation_id\":{},\"prompt_chars\":{},\"estimated_tokens\":{},\"fallback_reason\":{}}}\n",
        now_unix_secs(),
        json_escape(&res.job_id),
        json_escape(&res.title),
        json_escape(&res.model),
        if res.spawned { "true" } else { "false" },
        json_escape(&res.conversation_id),
        res.prompt_chars,
        res.estimated_tokens,
        json_escape(&res.fallback_reason)
    );
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = file.write_all(entry.as_bytes());
        let _ = crate::restrict_file_permissions(&log_path);
    }
}

/// Immediately package a compact slice handoff and (when available) spawn a fresh Antigravity conversation.
/// Falls back gracefully to returning the ready-to-paste `compact_prompt` when `spawn=false` or offline/Codex.
pub fn handoff_session_chat(
    rdir: &Path,
    input: CompactHandoffInput,
) -> Result<SessionHandoffResult, String> {
    let job = match input.job_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(jid) => Some(
            load_job(rdir, jid)?
                .ok_or_else(|| format!("Release job '{}' not found", jid))?,
        ),
        None => None,
    };

    let (title, compact_prompt) = build_compact_handoff_prompt(job.as_ref(), &input);
    let prompt_chars = compact_prompt.chars().count();
    let estimated_tokens = prompt_chars.div_ceil(4).max(1);
    let model = resolve_handoff_model(input.model.as_deref());

    let mut tags = Vec::new();
    push_unique(&mut tags, "moasis-slice");
    if let Some(ref j) = job {
        push_unique(&mut tags, &j.app);
        push_unique(&mut tags, &j.platform);
    }
    for t in &input.tags {
        push_unique(&mut tags, t);
    }

    let (spawned, conversation_id, fallback_reason) = if !input.spawn {
        (false, String::new(), "dry_run (spawn=false)".to_string())
    } else if std::env::var("MOASIS_DISABLE_AUTO_RESUME_CHAT")
        .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
        .unwrap_or(false)
    {
        (false, String::new(), "disabled_by_env".to_string())
    } else if cfg!(test)
        && std::env::var("ANTIGRAVITY_LS_ADDRESS")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .is_none()
    {
        (false, String::new(), "skipped_in_test".to_string())
    } else {
        match discover_antigravity_ls().and_then(|(addr, token)| {
            create_antigravity_conversation(&addr, &token, &title, &model, &tags, &compact_prompt)
        }) {
            Ok(conv_id) => {
                if input.notify {
                    send_macos_notification(
                        &title,
                        &format!("새 채팅({conv_id})으로 가벼운 슬라이스 핸드오프를 시작했습니다."),
                    );
                }
                (true, conv_id, String::new())
            }
            Err(err) => (false, String::new(), err),
        }
    };

    let result = SessionHandoffResult {
        ok: true,
        spawned,
        conversation_id,
        title,
        model,
        job_id: job.map(|j| j.job_id).unwrap_or_default(),
        tags,
        prompt_chars,
        estimated_tokens,
        compact_prompt,
        fallback_reason,
    };
    append_handoff_log(rdir, &result);
    Ok(result)
}

pub fn trigger_antigravity_resume_chat(
    title: &str,
    tags: &[String],
    model: &str,
    prompt: &str,
) -> Result<String, String> {
    if std::env::var("MOASIS_DISABLE_AUTO_RESUME_CHAT")
        .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
        .unwrap_or(false)
    {
        return Err("disabled_by_env".to_string());
    }
    if cfg!(test)
        && std::env::var("ANTIGRAVITY_LS_ADDRESS")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .is_none()
    {
        return Err("skipped_in_test".to_string());
    }
    let (addr, token) = discover_antigravity_ls()?;
    let conv_id = create_antigravity_conversation(&addr, &token, title, model, tags, prompt)?;
    send_macos_notification(
        title,
        &format!("로그인 완료 감지됨 · 새 채팅({conv_id})에서 작업을 재개했습니다."),
    );
    Ok(conv_id)
}

pub fn fire_resume(rdir: &Path, job_id: &str) -> Result<FireResumeResult, String> {
    let safe_id = sanitize_id(job_id)?;
    let mut sched = load_schedule(rdir, &safe_id)?
        .ok_or_else(|| format!("No resume schedule found for '{}'", safe_id))?;

    if sched.state != "scheduled" {
        if !sched.plist_path.is_empty() {
            uninstall_launchd_resume_agent(Path::new(&sched.plist_path));
        }
        return Ok(FireResumeResult {
            job_id: safe_id,
            outcome: format!("skipped_{}", sched.state),
            conversation_id: sched.created_conversation_id,
            message: format!("Schedule already in state '{}'", sched.state),
        });
    }

    if let Ok(Some(job)) = load_job(rdir, &safe_id) {
        if job.status == "released" {
            let _ = cancel_resume_schedule(rdir, &safe_id, "cancelled_already_released");
            return Ok(FireResumeResult {
                job_id: safe_id,
                outcome: "cancelled_already_released".to_string(),
                conversation_id: String::new(),
                message: "Job is already released; skipped new chat creation.".to_string(),
            });
        }
    }

    let title = format!("[M-Oasis Resume] {} ({})", sched.app, sched.platform);
    let tags = vec![
        "moasis-resume".to_string(),
        sched.app.clone(),
        sched.platform.clone(),
    ];

    let result = match discover_antigravity_ls().and_then(|(addr, token)| {
        create_antigravity_conversation(
            &addr,
            &token,
            &title,
            &sched.model,
            &tags,
            &sched.new_chat_prompt,
        )
    }) {
        Ok(conv_id) => {
            sched.state = "triggered".to_string();
            sched.created_conversation_id = conv_id.clone();
            sched.last_error.clear();
            sched.updated_at = now_unix_secs();
            save_schedule(rdir, &sched)?;
            if let Ok(Some(mut job)) = load_job(rdir, &safe_id) {
                job.resume_at = 0;
                job.updated_at = now_unix_secs();
                let _ = save_job(rdir, &job);
            }
            send_macos_notification(
                &title,
                &format!("새 채팅({})에서 릴리즈 확인을 재개했습니다.", conv_id),
            );
            FireResumeResult {
                job_id: safe_id,
                outcome: "triggered".to_string(),
                conversation_id: conv_id,
                message: "Created new Antigravity conversation to resume release.".to_string(),
            }
        }
        Err(err) => {
            sched.state = "due_pending_ls".to_string();
            sched.last_error = err.clone();
            sched.updated_at = now_unix_secs();
            save_schedule(rdir, &sched)?;
            send_macos_notification(
                &title,
                "대기 시간이 완료되었습니다. Antigravity를 열어 릴리즈를 확인해 주세요.",
            );
            FireResumeResult {
                job_id: safe_id,
                outcome: "due_pending_ls".to_string(),
                conversation_id: String::new(),
                message: err,
            }
        }
    };

    if !sched.plist_path.is_empty() {
        uninstall_launchd_resume_agent(Path::new(&sched.plist_path));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "moasis_release_hub_test_{}_{}_{}",
            name,
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        path
    }

    #[test]
    fn test_resume_checkpoint_and_cas_conflict() {
        let dir = temp_dir("cas");
        let (job, created) = resume_job(&dir, "Detox", Some("codex-1"), Some("ios")).unwrap();
        assert!(created);
        assert_eq!(job.job_id, "detox-ios");
        assert_eq!(job.revision, 1);
        assert_eq!(job.current_step, "preflight");

        // Resuming same app from another agent reuses existing job and bumps owner
        let (resumed, created2) = resume_job(&dir, "detox", Some("antigravity-2"), None).unwrap();
        assert!(!created2);
        assert_eq!(resumed.job_id, "detox-ios");
        assert_eq!(resumed.owner, "antigravity-2");
        assert_eq!(resumed.revision, 2);

        // Wrong expected_revision fails closed
        let conflict = checkpoint_job(
            &dir,
            CheckpointInput {
                job_id: "detox-ios".to_string(),
                step: Some("asc-upload".to_string()),
                expected_revision: Some(1),
                ..Default::default()
            },
        );
        assert!(conflict.is_err());
        assert!(conflict.unwrap_err().contains("revision_conflict"));

        // Matching expected_revision succeeds and preserves UTF-8/brackets
        let updated = checkpoint_job(
            &dir,
            CheckpointInput {
                job_id: "detox-ios".to_string(),
                step: Some("asc-submit".to_string()),
                status: Some("waiting_user".to_string()),
                next_action: Some("3F 브라우저로 App Store Connect 로그인 확인".to_string()),
                blocker: Some("ASC 세션 만료".to_string()),
                evidence: Some("[PASS] build 1.2.3+45 uploaded".to_string()),
                version: Some("1.2.3+45".to_string()),
                browser_url: Some("https://appstoreconnect.apple.com/apps".to_string()),
                expected_revision: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(updated.revision, 3);
        assert_eq!(updated.completed_steps, vec!["preflight".to_string()]);
        assert_eq!(updated.current_step, "asc-submit");
        assert_eq!(updated.status, "waiting_user");
        assert_eq!(updated.evidence, vec!["[PASS] build 1.2.3+45 uploaded".to_string()]);

        let listed = list_jobs(&dir, Some("detox"), Some("waiting_user")).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0], updated);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_work_lock_prevents_duplicate_agent_work() {
        let root = temp_dir("locks");
        let rdir = root.join("release-jobs");
        let lock1 = claim_work_lock(&rdir, "detox-android", "agent-a", 300, false, "Play Console").unwrap();
        assert_eq!(lock1.owner, "agent-a");

        // Second agent is blocked without force
        let conflict = claim_work_lock(&rdir, "detox-android", "agent-b", 300, false, "duplicate");
        assert!(conflict.is_err());
        assert!(conflict.unwrap_err().contains("WORK_LOCK_CONFLICT"));

        // Same agent can renew cleanly
        let renewed = claim_work_lock(&rdir, "detox-android", "agent-a", 600, false, "renew").unwrap();
        assert_eq!(renewed.owner, "agent-a");

        // Second agent cannot release first agent's lock
        assert!(release_work_lock(&rdir, "detox-android", "agent-b", false).is_err());

        // First agent releases cleanly, then second agent can claim
        assert!(release_work_lock(&rdir, "detox-android", "agent-a", false).unwrap());
        let lock2 = claim_work_lock(&rdir, "detox-android", "agent-b", 300, false, "handoff").unwrap();
        assert_eq!(lock2.owner, "agent-b");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_predict_and_schedule_resume_and_cancel() {
        let root = temp_dir("resume_sched");
        let rdir = root.join("release-jobs");
        let (job, _) = resume_job(&rdir, "detox", Some("antigravity"), Some("android")).unwrap();
        let updated = checkpoint_job(
            &rdir,
            CheckpointInput {
                job_id: job.job_id.clone(),
                step: Some("closed-test-review".to_string()),
                status: Some("submitted".to_string()),
                next_action: Some("Verify Play Console review and opt-in link".to_string()),
                browser_url: Some("https://play.google.com/apps/testing/com.isle.app".to_string()),
                expected_revision: Some(1),
                ..Default::default()
            },
        )
        .unwrap();

        let (predicted_secs, rationale) = predict_resume_delay(&updated, None, &[]);
        assert_eq!(predicted_secs, 14400);
        assert!(rationale.contains("4h"));

        let sched = schedule_resume(
            &rdir,
            ScheduleResumeInput {
                job_id: updated.job_id.clone(),
                check_urls: vec!["https://play.google.com/apps/testing/com.isle.app".to_string()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(sched.predicted_by, "auto_heuristic");
        assert_eq!(sched.delay_seconds, 14400);
        assert_eq!(sched.state, "scheduled");
        assert!(sched.new_chat_prompt.contains("detox-android"));
        assert!(sched.new_chat_prompt.contains("https://play.google.com/apps/testing/com.isle.app"));

        let reloaded_job = load_job(&rdir, &updated.job_id).unwrap().unwrap();
        assert_eq!(reloaded_job.resume_at, sched.resume_at);

        let all = list_resume_schedules(&rdir).unwrap();
        assert_eq!(all.len(), 1);

        let cancelled = cancel_resume_schedule(&rdir, &updated.job_id, "cancelled")
            .unwrap()
            .unwrap();
        assert_eq!(cancelled.state, "cancelled");

        let cleared_job = load_job(&rdir, &updated.job_id).unwrap().unwrap();
        assert_eq!(cleared_job.resume_at, 0);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_multiday_prediction_and_progress_loop_guard() {
        let root = temp_dir("progress_loop_guard");
        let rdir = root.join("release-jobs");
        let (job, _) = resume_job(&rdir, "risepomo", Some("antigravity"), Some("android")).unwrap();

        // 1. Submitted production review with "평균 2-3일" hint predicts 60h (216000s)
        let submitted = checkpoint_job(
            &rdir,
            CheckpointInput {
                job_id: job.job_id.clone(),
                step: Some("play-production-submit".to_string()),
                status: Some("submitted".to_string()),
                next_action: Some("프로덕션 심사 결과 확인 (평균 2-3일 소요)".to_string()),
                expected_revision: Some(1),
                ..Default::default()
            },
        )
        .unwrap();

        let (secs_2_3d, rationale) = predict_resume_delay(&submitted, None, &[]);
        assert_eq!(secs_2_3d, 216_000);
        assert!(rationale.contains("2-3 day"));

        let s1 = schedule_resume(
            &rdir,
            ScheduleResumeInput {
                job_id: submitted.job_id.clone(),
                follow_up_items: vec![
                    "Play Console 심사 승인 여부 확인".to_string(),
                    "승인 시 출시 완료 처리".to_string(),
                ],
                max_no_progress_attempts: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s1.attempt_count, 1);
        assert_eq!(s1.no_progress_streak, 0);
        assert!(s1.progress_detected);
        assert_eq!(s1.follow_up_items.len(), 2);

        // 2. Reschedule WITHOUT progress -> no_progress_streak increments to 1 + backoff
        let s2 = schedule_resume(
            &rdir,
            ScheduleResumeInput {
                job_id: submitted.job_id.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s2.attempt_count, 2);
        assert_eq!(s2.no_progress_streak, 1);
        assert!(!s2.progress_detected);
        assert_eq!(s2.follow_up_items.len(), 2); // carried over

        // 3. Reschedule AGAIN without progress -> hits max_no_progress_attempts (2) -> LOOP_GUARD_BLOCKED
        let blocked = schedule_resume(
            &rdir,
            ScheduleResumeInput {
                job_id: submitted.job_id.clone(),
                ..Default::default()
            },
        );
        assert!(blocked.is_err());
        assert!(blocked.unwrap_err().contains("LOOP_GUARD_BLOCKED"));

        // 4. Record real progress -> resets no_progress_streak to 0 and allows next check!
        let progressed = checkpoint_job(
            &rdir,
            CheckpointInput {
                job_id: submitted.job_id.clone(),
                step: Some("staged-rollout-50".to_string()),
                status: Some("in_progress".to_string()),
                next_action: Some("크래시율 확인 후 100% 롤아웃".to_string()),
                evidence: Some("심사 통과 후 50% 단계적 출시 시작".to_string()),
                expected_revision: Some(submitted.revision),
                ..Default::default()
            },
        )
        .unwrap();

        let s4 = schedule_resume(
            &rdir,
            ScheduleResumeInput {
                job_id: progressed.job_id.clone(),
                delay_seconds: Some(3600),
                follow_up_items: vec!["100% 롤아웃 전환".to_string()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s4.attempt_count, 3);
        assert_eq!(s4.no_progress_streak, 0);
        assert!(s4.progress_detected);
        assert_eq!(s4.follow_up_items, vec!["100% 롤아웃 전환".to_string()]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn compact_job_json_bounds_history_and_preserves_essential_fields() {
        let mut evidence = Vec::new();
        for i in 1..=10 {
            evidence.push(format!("step-{i}: {}", "x".repeat(260)));
        }
        let job = ReleaseJob {
            job_id: "detox-ios".to_string(),
            app: "detox".to_string(),
            platform: "ios".to_string(),
            version: "1.4.0+50".to_string(),
            status: "in_progress".to_string(),
            current_step: "asc-submit".to_string(),
            completed_steps: vec![
                "s1".into(),
                "s2".into(),
                "s3".into(),
                "s4".into(),
                "s5".into(),
                "s6".into(),
            ],
            next_action: "Submit build 50 for App Store review".to_string(),
            blocker: String::new(),
            owner: "agent".to_string(),
            evidence,
            browser_url: "https://appstoreconnect.apple.com".to_string(),
            created_at: 100,
            updated_at: 200,
            revision: 7,
            resume_at: 0,
            resume_reason: String::new(),
        };
        let compact = job_to_compact_json(&job);
        assert!(compact.contains("\"compact\":true"));
        assert!(compact.contains("\"completed_steps_count\":6"));
        assert!(compact.contains("\"evidence_count\":10"));
        assert!(!compact.contains("\"s1\""));
        assert!(compact.contains("\"s6\""));
        assert!(!compact.contains("step-1:"));
        assert!(compact.contains("step-10:"));
        assert!(compact.len() < job_to_json(&job).len());
    }

    #[test]
    fn session_handoff_builds_compact_prompt_and_spawns_via_antigravity_ls() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let _guard = crate::test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!(
            "moasis_handoff_chat_test_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let rdir = root.join("release-jobs");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&rdir).unwrap();

        let (job, _) = resume_job(&rdir, "detox", Some("tester"), Some("ios")).unwrap();
        let job = checkpoint_job(
            &rdir,
            CheckpointInput {
                job_id: job.job_id,
                step: Some("metadata-saved".to_string()),
                status: Some("in_progress".to_string()),
                next_action: Some("Verify build 55 and submit review".to_string()),
                evidence: Some("Screenshots uploaded".to_string()),
                version: Some("1.5.0+55".to_string()),
                browser_url: Some("https://appstoreconnect.apple.com/apps/1".to_string()),
                expected_revision: Some(1),
                ..Default::default()
            },
        )
        .unwrap();

        // 1. Dry-run returns compact prompt without touching LS
        let dry = handoff_session_chat(
            &rdir,
            CompactHandoffInput {
                job_id: Some(job.job_id.clone()),
                files: vec!["pubspec.yaml".to_string()],
                notes: Some("Keep this slice focused on ASC submission".to_string()),
                spawn: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!dry.spawned);
        assert_eq!(dry.fallback_reason, "dry_run (spawn=false)");
        assert!(dry.compact_prompt.contains("moasis_release_resume(job_id_or_app=\"detox-ios\", compact=true)"));
        assert!(dry.compact_prompt.contains("threef_aria"));
        assert!(dry.prompt_chars <= 2400);

        // 2. Live spawn against mock Antigravity LS + projectId
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock LS");
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.contains("/product.v1.ConversationService/CreateConversation"));
            assert!(req.contains("\"projectId\":\"proj-test-99\""));
            assert!(req.contains("moasis-slice"));
            assert!(req.contains("detox-ios"));
            let payload = r#"{"id":"conv-slice-777"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        std::env::set_var("ANTIGRAVITY_LS_ADDRESS", format!("127.0.0.1:{port}"));
        std::env::set_var("ANTIGRAVITY_CSRF_TOKEN", "csrf-slice-token");
        std::env::set_var("ANTIGRAVITY_PROJECT_ID", "proj-test-99");
        std::env::remove_var("MOASIS_DISABLE_AUTO_RESUME_CHAT");

        let spawned = handoff_session_chat(
            &rdir,
            CompactHandoffInput {
                job_id: Some(job.job_id.clone()),
                spawn: true,
                ..Default::default()
            },
        )
        .unwrap();

        std::env::remove_var("ANTIGRAVITY_LS_ADDRESS");
        std::env::remove_var("ANTIGRAVITY_CSRF_TOKEN");
        std::env::remove_var("ANTIGRAVITY_PROJECT_ID");
        handle.join().unwrap();

        assert!(spawned.spawned);
        assert_eq!(spawned.conversation_id, "conv-slice-777");
        assert!(root.join("session-handoffs.jsonl").is_file());

        let _ = fs::remove_dir_all(&root);
    }
}
