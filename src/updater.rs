use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{extract_json_string_field, json_escape, user_home_dir};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_UPDATE_REPO: &str = "delight0517-art/moasis-cli";
pub const AUTO_UPDATE_LABEL: &str = "com.moasis.autoupdate";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoUpdateAction {
    On,
    Off,
    Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOptions {
    pub check_only: bool,
    pub force: bool,
    pub from_source: bool,
    pub quiet: bool,
    pub auto: Option<AutoUpdateAction>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub html_url: String,
    pub asset_url: Option<String>,
    pub asset_name: Option<String>,
    pub checksums_url: Option<String>,
}

pub fn current_target_triple() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "x86_64-apple-darwin"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "x86_64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "x86_64-pc-windows-msvc"
    } else {
        "unknown"
    }
}

pub fn update_repo() -> String {
    env::var("MOASIS_UPDATE_REPO")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_UPDATE_REPO.to_string())
}

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let stripped = raw.trim().trim_start_matches(['v', 'V']);
    let core = stripped.split(['-', '+']).next()?.trim();
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn is_newer_version(latest: &str, current: &str) -> bool {
    match (parse_semver(latest), parse_semver(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

fn data_dir() -> PathBuf {
    if let Ok(val) = env::var("MOASIS_DATA_DIR") {
        if !val.trim().is_empty() {
            return PathBuf::from(val.trim());
        }
    }
    user_home_dir().join(".local").join("share").join("moasis")
}

fn update_state_path() -> PathBuf {
    data_dir().join("update-state.json")
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn write_update_state(
    status: &str,
    latest_tag: &str,
    auto_enabled: Option<bool>,
    note: &str,
) {
    let path = update_state_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let existing = fs::read_to_string(&path).unwrap_or_default();
    let resolved_auto = auto_enabled.unwrap_or_else(|| {
        crate::extract_json_bool_field(&existing, "auto_update_enabled")
            .unwrap_or_else(is_auto_update_installed)
    });
    let body = format!(
        "{{\n  \"current_version\": {},\n  \"latest_known_version\": {},\n  \"target\": {},\n  \"repo\": {},\n  \"auto_update_enabled\": {},\n  \"last_status\": {},\n  \"last_note\": {},\n  \"checked_at_secs\": {}\n}}\n",
        json_escape(VERSION),
        json_escape(latest_tag),
        json_escape(current_target_triple()),
        json_escape(&update_repo()),
        if resolved_auto { "true" } else { "false" },
        json_escape(status),
        json_escape(note),
        now_unix_secs(),
    );
    let _ = fs::write(&path, body);
}

fn collect_download_urls(json: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let needle = "\"browser_download_url\"";
    let mut offset = 0usize;
    while let Some(pos) = json[offset..].find(needle) {
        let after_key = &json[offset + pos + needle.len()..];
        let trimmed = after_key.trim_start();
        if let Some(after_colon) = trimmed.strip_prefix(':') {
            let val_start = after_colon.trim_start();
            if let Some(inner) = val_start.strip_prefix('"') {
                let mut url = String::new();
                let mut escaped = false;
                for ch in inner.chars() {
                    if escaped {
                        url.push(ch);
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == '"' {
                        break;
                    } else {
                        url.push(ch);
                    }
                }
                if !url.is_empty() {
                    urls.push(url);
                }
            }
        }
        offset += pos + needle.len();
    }
    urls
}

pub fn parse_release_json(json: &str, target_triple: &str) -> Result<ReleaseInfo, String> {
    let tag_name = extract_json_string_field(json, "tag_name")
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "GitHub release JSON missing tag_name".to_string())?;
    let html_url = extract_json_string_field(json, "html_url").unwrap_or_default();
    let urls = collect_download_urls(json);

    let archive_ext = if target_triple.contains("windows") {
        ".zip"
    } else {
        ".tar.gz"
    };
    let expected_suffix = format!("-{target_triple}{archive_ext}");
    let asset_url = urls
        .iter()
        .find(|u| u.ends_with(&expected_suffix))
        .cloned();
    let asset_name = asset_url
        .as_deref()
        .and_then(|u| u.rsplit('/').next())
        .map(|s| s.to_string());
    let checksums_url = urls
        .iter()
        .find(|u| {
            u.ends_with("/checksums.txt")
                || u.ends_with("/SHA256SUMS")
                || u.ends_with(".sha256")
        })
        .cloned();

    Ok(ReleaseInfo {
        tag_name,
        html_url,
        asset_url,
        asset_name,
        checksums_url,
    })
}

fn curl_get_text(url: &str) -> Result<String, String> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "10",
            "--max-time",
            "30",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            &format!("User-Agent: moasis-cli/{VERSION}"),
            url,
        ])
        .output()
        .map_err(|e| format!("Failed to invoke curl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("curl GET {url} failed: {err}"));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("Invalid UTF-8 response from {url}: {e}"))
}

fn curl_download_file(url: &str, dest: &Path) -> Result<(), String> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "10",
            "--max-time",
            "120",
            "-H",
            &format!("User-Agent: moasis-cli/{VERSION}"),
            "-o",
            &dest.to_string_lossy(),
            url,
        ])
        .output()
        .map_err(|e| format!("Failed to invoke curl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("curl download {url} failed: {err}"));
    }
    Ok(())
}

pub fn fetch_latest_release(repo: &str) -> Result<ReleaseInfo, String> {
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let body = curl_get_text(&url)?;
    parse_release_json(&body, current_target_triple())
}

pub fn parse_checksum_for_file(checksums_text: &str, filename: &str) -> Option<String> {
    for line in checksums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(name_raw) = parts.next() else { continue };
        let name = name_raw.trim_start_matches('*');
        let base = Path::new(name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(name);
        if base == filename || name == filename {
            let clean_hash = hash.to_ascii_lowercase();
            if clean_hash.len() == 64 && clean_hash.chars().all(|c| c.is_ascii_hexdigit()) {
                return Some(clean_hash);
            }
        }
    }
    None
}

fn compute_sha256(path: &Path) -> Result<String, String> {
    let path_str = path.to_string_lossy().to_string();
    let candidates: &[(&str, &[&str])] = &[
        ("shasum", &["-a", "256", &path_str]),
        ("sha256sum", &[&path_str]),
    ];
    for (cmd, args) in candidates {
        if let Ok(out) = Command::new(cmd).args(*args).output() {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(hex) = text.split_whitespace().next() {
                    return Ok(hex.to_ascii_lowercase());
                }
            }
        }
    }
    Err("Neither shasum nor sha256sum is available to verify download checksum".to_string())
}

pub fn resolve_install_bin_path() -> PathBuf {
    if let Ok(custom) = env::var("MOASIS_BIN_PATH") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom.trim());
        }
    }
    let default_bin = user_home_dir().join(".local").join("bin").join("moasis");
    if let Ok(exe) = env::current_exe() {
        let exe_str = exe.to_string_lossy();
        if !exe_str.contains("/target/release/") && !exe_str.contains("/target/debug/") {
            return exe;
        }
    }
    default_bin
}

fn install_binary_atomically(staged_bin: &Path, dest_bin: &Path) -> Result<(), String> {
    if let Some(parent) = dest_bin.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create bin dir {}: {e}", parent.display()))?;
    }

    // Smoke-test the staged binary before replacing the live executable.
    let probe = Command::new(staged_bin)
        .arg("--version")
        .output()
        .map_err(|e| format!("Failed to execute staged binary {}: {e}", staged_bin.display()))?;
    if !probe.status.success() {
        return Err(format!(
            "Staged binary failed --version check ({})",
            probe.status
        ));
    }

    if dest_bin.exists() || dest_bin.symlink_metadata().is_ok() {
        let backup = dest_bin.with_extension("bak");
        if dest_bin
            .symlink_metadata()
            .map(|m| !m.file_type().is_symlink())
            .unwrap_or(false)
        {
            let _ = fs::copy(dest_bin, &backup);
        }
    }

    let tmp_dest = dest_bin.with_extension(format!("new.{}", std::process::id()));
    fs::copy(staged_bin, &tmp_dest)
        .map_err(|e| format!("Failed to copy binary to {}: {e}", tmp_dest.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_dest, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("Failed to chmod {}: {e}", tmp_dest.display()))?;
    }

    fs::rename(&tmp_dest, dest_bin)
        .map_err(|e| format!("Failed to install binary at {}: {e}", dest_bin.display()))?;

    // Keep sibling `moasis-cli` symlink pointing to `moasis` in the same bin directory.
    #[cfg(unix)]
    if let Some(parent) = dest_bin.parent() {
        if dest_bin.file_name().and_then(|n| n.to_str()) == Some("moasis") {
            let cli_link = parent.join("moasis-cli");
            let _ = fs::remove_file(&cli_link);
            let _ = std::os::unix::fs::symlink("moasis", &cli_link);
        }
    }
    Ok(())
}

fn find_extracted_binary(dir: &Path) -> Option<PathBuf> {
    for name in ["moasis", "moasis-cli", "moasis.exe", "moasis-cli.exe"] {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = find_extracted_binary(&path) {
                    return Some(found);
                }
            }
        }
    }
    None
}

fn update_from_release(release: &ReleaseInfo, quiet: bool) -> Result<String, String> {
    let asset_url = release
        .asset_url
        .as_deref()
        .ok_or_else(|| format!("No prebuilt asset for target {}", current_target_triple()))?;
    let asset_name = release
        .asset_name
        .as_deref()
        .unwrap_or("moasis-cli-release.tar.gz");

    let temp_dir = env::temp_dir().join(format!("moasis_update_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir)
        .map_err(|e| format!("Failed to create temp dir {}: {e}", temp_dir.display()))?;

    let archive_path = temp_dir.join(asset_name);
    if !quiet {
        println!("Downloading {} ({})...", asset_name, release.tag_name);
    }
    curl_download_file(asset_url, &archive_path)?;

    if let Some(ref csum_url) = release.checksums_url {
        let csum_text = curl_get_text(csum_url)?;
        if let Some(expected_hash) = parse_checksum_for_file(&csum_text, asset_name) {
            let actual_hash = compute_sha256(&archive_path)?;
            if actual_hash != expected_hash {
                let _ = fs::remove_dir_all(&temp_dir);
                return Err(format!(
                    "SHA-256 checksum mismatch for {asset_name}: expected {expected_hash}, got {actual_hash}"
                ));
            }
            if !quiet {
                println!("Verified SHA-256 checksum: {actual_hash}");
            }
        }
    }

    let extract_dir = temp_dir.join("extract");
    fs::create_dir_all(&extract_dir)
        .map_err(|e| format!("Failed to create extract dir: {e}"))?;
    let tar_out = Command::new("tar")
        .args([
            "-xzf",
            &archive_path.to_string_lossy(),
            "-C",
            &extract_dir.to_string_lossy(),
        ])
        .output()
        .map_err(|e| format!("Failed to run tar: {e}"))?;
    if !tar_out.status.success() {
        let err = String::from_utf8_lossy(&tar_out.stderr);
        let _ = fs::remove_dir_all(&temp_dir);
        return Err(format!("Failed to extract archive: {err}"));
    }

    let staged_bin = find_extracted_binary(&extract_dir).ok_or_else(|| {
        let _ = fs::remove_dir_all(&temp_dir);
        "Downloaded release archive did not contain moasis binary".to_string()
    })?;

    let dest_bin = resolve_install_bin_path();
    let res = install_binary_atomically(&staged_bin, &dest_bin);
    let _ = fs::remove_dir_all(&temp_dir);
    res?;

    write_update_state("updated_release", &release.tag_name, None, "binary replaced");
    Ok(format!(
        "Updated moasis-cli to {} at {}",
        release.tag_name,
        dest_bin.display()
    ))
}

fn resolve_or_clone_source_dir(repo: &str, quiet: bool) -> Result<PathBuf, String> {
    if let Ok(custom) = env::var("MOASIS_SRC_DIR") {
        let pb = PathBuf::from(custom.trim());
        if pb.join("Cargo.toml").is_file() {
            return Ok(pb);
        }
    }
    let managed = data_dir().join("src");
    if managed.join(".git").is_dir() && managed.join("Cargo.toml").is_file() {
        if !quiet {
            println!("Pulling latest source in {}...", managed.display());
        }
        let pull = Command::new("git")
            .args(["-C", &managed.to_string_lossy(), "pull", "--ff-only"])
            .output()
            .map_err(|e| format!("Failed to run git pull: {e}"))?;
        if !pull.status.success() {
            let err = String::from_utf8_lossy(&pull.stderr);
            return Err(format!("git pull failed in {}: {err}", managed.display()));
        }
        return Ok(managed);
    }

    if let Some(parent) = managed.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    }
    let repo_url = format!("https://github.com/{repo}.git");
    if !quiet {
        println!("Cloning {} -> {}...", repo_url, managed.display());
    }
    let clone = Command::new("git")
        .args(["clone", "--depth", "1", &repo_url, &managed.to_string_lossy()])
        .output()
        .map_err(|e| format!("Failed to run git clone: {e}"))?;
    if !clone.status.success() {
        let err = String::from_utf8_lossy(&clone.stderr);
        return Err(format!("git clone failed: {err}"));
    }
    Ok(managed)
}

fn update_from_source(repo: &str, quiet: bool) -> Result<String, String> {
    let src_dir = resolve_or_clone_source_dir(repo, quiet)?;
    if !quiet {
        println!("Building release binary with cargo...");
    }
    let build = Command::new("cargo")
        .args(["build", "--release"])
        .current_dir(&src_dir)
        .output()
        .map_err(|e| format!("Failed to invoke cargo: {e}"))?;
    if !build.status.success() {
        let stderr = String::from_utf8_lossy(&build.stderr);
        return Err(format!("cargo build --release failed:\n{stderr}"));
    }
    let built_bin = src_dir.join("target").join("release").join("moasis-cli");
    if !built_bin.is_file() {
        return Err(format!("Built binary missing at {}", built_bin.display()));
    }
    let dest_bin = resolve_install_bin_path();
    install_binary_atomically(&built_bin, &dest_bin)?;
    write_update_state("updated_source", VERSION, None, "rebuilt from source");
    Ok(format!(
        "Built and installed moasis-cli from {} -> {}",
        src_dir.display(),
        dest_bin.display()
    ))
}

pub fn auto_update_plist_path() -> PathBuf {
    user_home_dir()
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{AUTO_UPDATE_LABEL}.plist"))
}

pub fn is_auto_update_installed() -> bool {
    auto_update_plist_path().is_file()
}

fn current_uid() -> String {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "501".to_string())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn set_auto_update(action: AutoUpdateAction) -> Result<String, String> {
    let plist_path = auto_update_plist_path();
    match action {
        AutoUpdateAction::Status => {
            let state_raw = fs::read_to_string(update_state_path()).unwrap_or_else(|_| "{}".into());
            let installed = is_auto_update_installed();
            Ok(format!(
                "{{\"ok\":true,\"version\":{},\"target\":{},\"repo\":{},\"auto_update_enabled\":{},\"plist_path\":{},\"state\":{}}}",
                json_escape(VERSION),
                json_escape(current_target_triple()),
                json_escape(&update_repo()),
                if installed { "true" } else { "false" },
                json_escape(&plist_path.to_string_lossy()),
                state_raw.trim()
            ))
        }
        AutoUpdateAction::Off => {
            if cfg!(target_os = "macos") {
                let uid = current_uid();
                let domain = format!("gui/{uid}");
                let _ = Command::new("launchctl")
                    .args(["bootout", &domain, &plist_path.to_string_lossy()])
                    .output();
                if plist_path.exists() {
                    fs::remove_file(&plist_path)
                        .map_err(|e| format!("Failed to remove {}: {e}", plist_path.display()))?;
                }
            }
            write_update_state("auto_update_disabled", VERSION, Some(false), "disabled");
            Ok("Auto-update disabled.".to_string())
        }
        AutoUpdateAction::On => {
            if !cfg!(target_os = "macos") {
                return Err(
                    "Automatic background LaunchAgent is macOS-only. On Linux/Windows, schedule `moasis update --quiet` via cron or systemd timer."
                        .to_string(),
                );
            }
            if let Some(parent) = plist_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create LaunchAgents dir: {e}"))?;
            }
            let bin_path = resolve_install_bin_path();
            let log_dir = data_dir().join("logs");
            let _ = fs::create_dir_all(&log_dir);
            let stdout_log = log_dir.join("autoupdate.log");
            let stderr_log = log_dir.join("autoupdate.err.log");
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
    <string>update</string>\n\
    <string>--quiet</string>\n\
  </array>\n\
  <key>StartInterval</key>\n\
  <integer>86400</integer>\n\
  <key>RunAtLoad</key>\n\
  <false/>\n\
  <key>StandardOutPath</key>\n\
  <string>{}</string>\n\
  <key>StandardErrorPath</key>\n\
  <string>{}</string>\n\
</dict>\n\
</plist>\n",
                xml_escape(AUTO_UPDATE_LABEL),
                xml_escape(&bin_path.to_string_lossy()),
                xml_escape(&stdout_log.to_string_lossy()),
                xml_escape(&stderr_log.to_string_lossy()),
            );
            fs::write(&plist_path, plist_body)
                .map_err(|e| format!("Failed to write {}: {e}", plist_path.display()))?;
            let uid = current_uid();
            let domain = format!("gui/{uid}");
            let _ = Command::new("launchctl")
                .args(["bootout", &domain, &plist_path.to_string_lossy()])
                .output();
            let boot = Command::new("launchctl")
                .args(["bootstrap", &domain, &plist_path.to_string_lossy()])
                .output()
                .map_err(|e| format!("Failed to run launchctl bootstrap: {e}"))?;
            if !boot.status.success() {
                let err = String::from_utf8_lossy(&boot.stderr);
                return Err(format!("launchctl bootstrap failed: {err}"));
            }
            write_update_state("auto_update_enabled", VERSION, Some(true), "daily 86400s");
            Ok(format!(
                "Auto-update enabled (daily background check) -> {}",
                plist_path.display()
            ))
        }
    }
}

pub fn run_update(opts: UpdateOptions) -> Result<String, String> {
    if let Some(action) = opts.auto {
        return set_auto_update(action);
    }

    let repo = update_repo();
    if opts.from_source {
        return update_from_source(&repo, opts.quiet);
    }

    match fetch_latest_release(&repo) {
        Ok(release) => {
            let newer = is_newer_version(&release.tag_name, VERSION);
            if opts.check_only {
                let status = if newer { "update_available" } else { "up_to_date" };
                write_update_state(status, &release.tag_name, None, "checked");
                return Ok(format!(
                    "{{\"ok\":true,\"status\":{},\"current_version\":{},\"latest_version\":{},\"update_available\":{},\"asset_available\":{},\"release_url\":{}}}",
                    json_escape(status),
                    json_escape(VERSION),
                    json_escape(&release.tag_name),
                    if newer { "true" } else { "false" },
                    if release.asset_url.is_some() { "true" } else { "false" },
                    json_escape(&release.html_url),
                ));
            }
            if !newer && !opts.force {
                write_update_state("up_to_date", &release.tag_name, None, "already latest");
                if opts.quiet {
                    return Ok(String::new());
                }
                return Ok(format!(
                    "moasis-cli is already up to date (v{VERSION}, latest: {}).",
                    release.tag_name
                ));
            }
            if release.asset_url.is_some() {
                update_from_release(&release, opts.quiet)
            } else {
                update_from_source(&repo, opts.quiet)
            }
        }
        Err(err) => {
            if opts.check_only {
                write_update_state("check_failed", VERSION, None, &err);
                return Err(err);
            }
            if opts.force {
                update_from_source(&repo, opts.quiet)
            } else {
                write_update_state("check_failed", VERSION, None, &err);
                Err(format!(
                    "Could not check GitHub Releases for {repo} ({err}). Pass --from-source to build directly from git."
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_semver_parse_and_compare() {
        assert_eq!(parse_semver("0.3.0"), Some((0, 3, 0)));
        assert_eq!(parse_semver("v1.2.10"), Some((1, 2, 10)));
        assert_eq!(parse_semver("v0.4.0-rc.1"), Some((0, 4, 0)));
        assert_eq!(parse_semver("invalid"), None);
        assert!(is_newer_version("v0.4.0", "0.3.0"));
        assert!(is_newer_version("v1.0.0", "0.99.99"));
        assert!(!is_newer_version("v0.3.0", "0.3.0"));
        assert!(!is_newer_version("v0.2.9", "0.3.0"));
    }

    #[test]
    fn test_parse_release_json_and_checksums() {
        let sample = r#"{
          "tag_name": "v0.4.0",
          "html_url": "https://github.com/delight0517-art/moasis-cli/releases/tag/v0.4.0",
          "assets": [
            {
              "name": "moasis-cli-v0.4.0-aarch64-apple-darwin.tar.gz",
              "browser_download_url": "https://github.com/delight0517-art/moasis-cli/releases/download/v0.4.0/moasis-cli-v0.4.0-aarch64-apple-darwin.tar.gz"
            },
            {
              "name": "checksums.txt",
              "browser_download_url": "https://github.com/delight0517-art/moasis-cli/releases/download/v0.4.0/checksums.txt"
            }
          ]
        }"#;
        let info = parse_release_json(sample, "aarch64-apple-darwin").unwrap();
        assert_eq!(info.tag_name, "v0.4.0");
        assert_eq!(
            info.asset_name.as_deref(),
            Some("moasis-cli-v0.4.0-aarch64-apple-darwin.tar.gz")
        );
        assert!(info.checksums_url.is_some());

        let csums = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  moasis-cli-v0.4.0-aarch64-apple-darwin.tar.gz\n";
        assert_eq!(
            parse_checksum_for_file(csums, "moasis-cli-v0.4.0-aarch64-apple-darwin.tar.gz")
                .as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
    }
}
