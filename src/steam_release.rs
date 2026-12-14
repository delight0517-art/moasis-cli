use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::release_hub::{self, CheckpointInput};
use crate::threef_browser;
use crate::{extract_json_string_field, extract_json_u64_field, json_escape};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamAppConfig {
    pub slug: String,
    pub name: String,
    pub app_id: String,
    pub depot_id: String,
    pub content_root: String,
    pub default_branch: String,
    pub steam_user: String,
    pub updated_at: u64,
}

pub fn steam_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("MOASIS_STEAM_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    crate::user_home_dir()
        .join(".local")
        .join("share")
        .join("moasis")
        .join("steam")
}

fn validate_numeric_id(raw: &str, label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 16 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("Invalid {label} '{raw}' (expected digits only)"));
    }
    Ok(trimmed.to_string())
}

pub fn find_steamcmd() -> Option<String> {
    if let Ok(custom) = std::env::var("STEAMCMD_BIN") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() && Path::new(trimmed).exists() {
            return Some(trimmed.to_string());
        }
    }
    let home = crate::user_home_dir();
    let mut candidates = vec![
        home.join("steamcmd/steamcmd.sh").display().to_string(),
        home.join("steamcmd/steamcmd.exe").display().to_string(),
    ];
    if cfg!(target_os = "windows") {
        candidates.extend([
            r"C:\steamcmd\steamcmd.exe".to_string(),
            r"C:\Program Files (x86)\Steam\steamcmd.exe".to_string(),
            r"C:\Program Files\Steam\steamcmd.exe".to_string(),
        ]);
    } else {
        candidates.extend([
            "/opt/homebrew/bin/steamcmd".to_string(),
            "/usr/local/bin/steamcmd".to_string(),
            home.join("Library/Application Support/Steam/steamcmd.sh")
                .display()
                .to_string(),
        ]);
    }
    for candidate in candidates {
        if Path::new(&candidate).exists() {
            return Some(candidate);
        }
    }
    let locator = if cfg!(target_os = "windows") { "where" } else { "which" };
    if let Ok(out) = Command::new(locator).arg("steamcmd").output() {
        if out.status.success() {
            let resolved = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !resolved.is_empty() {
                return Some(resolved);
            }
        }
    }
    None
}

pub fn config_to_json(cfg: &SteamAppConfig) -> String {
    format!(
        "{{\"slug\":{},\"name\":{},\"app_id\":{},\"depot_id\":{},\"content_root\":{},\"default_branch\":{},\"steam_user\":{},\"updated_at\":{}}}",
        json_escape(&cfg.slug),
        json_escape(&cfg.name),
        json_escape(&cfg.app_id),
        json_escape(&cfg.depot_id),
        json_escape(&cfg.content_root),
        json_escape(&cfg.default_branch),
        json_escape(&cfg.steam_user),
        cfg.updated_at
    )
}

pub fn apps_to_json(apps: &[SteamAppConfig]) -> String {
    let mut out = format!("{{\"count\":{},\"apps\":[", apps.len());
    for (idx, app) in apps.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&config_to_json(app));
    }
    out.push_str("]}");
    out
}

fn parse_config_json(raw: &str) -> Result<SteamAppConfig, String> {
    let slug = extract_json_string_field(raw, "slug")
        .ok_or_else(|| "SteamAppConfig missing slug".to_string())?;
    let name = extract_json_string_field(raw, "name").unwrap_or_else(|| slug.clone());
    let app_id = extract_json_string_field(raw, "app_id")
        .ok_or_else(|| "SteamAppConfig missing app_id".to_string())?;
    let depot_id = extract_json_string_field(raw, "depot_id")
        .ok_or_else(|| "SteamAppConfig missing depot_id".to_string())?;
    let content_root = extract_json_string_field(raw, "content_root").unwrap_or_default();
    let default_branch =
        extract_json_string_field(raw, "default_branch").unwrap_or_else(|| "default".to_string());
    let steam_user = extract_json_string_field(raw, "steam_user").unwrap_or_default();
    let updated_at = extract_json_u64_field(raw, "updated_at").unwrap_or(0);
    Ok(SteamAppConfig {
        slug,
        name,
        app_id,
        depot_id,
        content_root,
        default_branch,
        steam_user,
        updated_at,
    })
}

fn apps_dir(dir: &Path) -> PathBuf {
    dir.join("apps")
}

fn vdf_dir(dir: &Path, slug: &str) -> PathBuf {
    dir.join("vdf").join(slug)
}

fn output_dir(dir: &Path, slug: &str) -> PathBuf {
    dir.join("output").join(slug)
}

fn save_config(dir: &Path, cfg: &SteamAppConfig) -> Result<(), String> {
    let adir = apps_dir(dir);
    fs::create_dir_all(&adir)
        .map_err(|e| format!("Failed to create steam apps dir {}: {e}", adir.display()))?;
    crate::restrict_dir_permissions(dir);
    crate::restrict_dir_permissions(&adir);

    let target = adir.join(format!("{}.json", cfg.slug));
    let tmp = adir.join(format!(".{}.{}.tmp", cfg.slug, std::process::id()));
    let encoded = format!("{}\n", config_to_json(cfg));
    fs::write(&tmp, encoded.as_bytes())
        .map_err(|e| format!("Failed to write temp steam config {}: {e}", tmp.display()))?;
    crate::restrict_file_permissions(&tmp)?;
    fs::rename(&tmp, &target)
        .map_err(|e| format!("Failed to save steam config {}: {e}", target.display()))?;
    Ok(())
}

pub fn list_apps(dir: &Path) -> Result<Vec<SteamAppConfig>, String> {
    let adir = apps_dir(dir);
    if !adir.exists() {
        return Ok(Vec::new());
    }
    let mut apps = Vec::new();
    let entries = fs::read_dir(&adir)
        .map_err(|e| format!("Failed to read steam apps dir {}: {e}", adir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(cfg) = parse_config_json(&raw) {
                apps.push(cfg);
            }
        }
    }
    apps.sort_by(|a, b| a.slug.cmp(&b.slug));
    Ok(apps)
}

pub fn load_app(dir: &Path, slug_or_app_id: &str) -> Result<Option<SteamAppConfig>, String> {
    let trimmed = slug_or_app_id.trim();
    if trimmed.is_empty() {
        return Err("slug_or_app_id must not be empty".to_string());
    }
    if let Ok(slug) = release_hub::sanitize_id(trimmed) {
        let candidate = apps_dir(dir).join(format!("{slug}.json"));
        if candidate.exists() {
            let raw = fs::read_to_string(&candidate)
                .map_err(|e| format!("Failed to read {}: {e}", candidate.display()))?;
            return parse_config_json(&raw).map(Some);
        }
    }
    let all = list_apps(dir)?;
    Ok(all
        .into_iter()
        .find(|a| a.app_id == trimmed || a.slug.eq_ignore_ascii_case(trimmed)))
}

fn vdf_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn write_vdf_files(
    dir: &Path,
    cfg: &SteamAppConfig,
    desc: Option<&str>,
    branch: Option<&str>,
    preview: bool,
) -> Result<(PathBuf, PathBuf, String), String> {
    let vdir = vdf_dir(dir, &cfg.slug);
    let odir = output_dir(dir, &cfg.slug);
    fs::create_dir_all(&vdir)
        .map_err(|e| format!("Failed to create VDF dir {}: {e}", vdir.display()))?;
    fs::create_dir_all(&odir)
        .map_err(|e| format!("Failed to create Steam output dir {}: {e}", odir.display()))?;

    let depot_vdf_path = vdir.join(format!("depot_build_{}.vdf", cfg.depot_id));
    let app_vdf_path = vdir.join(format!("app_build_{}.vdf", cfg.app_id));

    let depot_vdf = format!(
        "\"DepotBuildConfig\"\n{{\n\t\"DepotID\" \"{}\"\n\t\"FileMapping\"\n\t{{\n\t\t\"LocalPath\" \"*\"\n\t\t\"DepotPath\" \".\"\n\t\t\"recursive\" \"1\"\n\t}}\n\t\"FileExclusion\" \"*.pdb\"\n\t\"FileExclusion\" \".DS_Store\"\n\t\"FileExclusion\" \"*.log\"\n}}\n",
        vdf_escape(&cfg.depot_id)
    );
    fs::write(&depot_vdf_path, depot_vdf.as_bytes())
        .map_err(|e| format!("Failed to write {}: {e}", depot_vdf_path.display()))?;

    let effective_branch = branch
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(cfg.default_branch.as_str());
    let effective_desc = desc
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("M-Oasis release build for {}", cfg.name));
    let preview_flag = if preview { "1" } else { "0" };
    let set_live_line = if effective_branch == "none" || preview {
        String::new()
    } else {
        format!("\t\"SetLive\" \"{}\"\n", vdf_escape(effective_branch))
    };

    let app_vdf = format!(
        "\"AppBuild\"\n{{\n\t\"AppID\" \"{}\"\n\t\"Desc\" \"{}\"\n\t\"Preview\" \"{}\"\n{}\t\"ContentRoot\" \"{}\"\n\t\"BuildOutput\" \"{}\"\n\t\"Depots\"\n\t{{\n\t\t\"{}\" \"{}\"\n\t}}\n}}\n",
        vdf_escape(&cfg.app_id),
        vdf_escape(&effective_desc),
        preview_flag,
        set_live_line,
        vdf_escape(&cfg.content_root),
        vdf_escape(&odir.to_string_lossy()),
        vdf_escape(&cfg.depot_id),
        vdf_escape(&depot_vdf_path.to_string_lossy())
    );
    fs::write(&app_vdf_path, app_vdf.as_bytes())
        .map_err(|e| format!("Failed to write {}: {e}", app_vdf_path.display()))?;

    Ok((app_vdf_path, depot_vdf_path, effective_branch.to_string()))
}

pub fn init_app(dir: &Path, mut cfg: SteamAppConfig) -> Result<SteamAppConfig, String> {
    cfg.slug = release_hub::sanitize_id(&cfg.slug)?;
    cfg.app_id = validate_numeric_id(&cfg.app_id, "app_id")?;
    cfg.depot_id = validate_numeric_id(&cfg.depot_id, "depot_id")?;
    if cfg.name.trim().is_empty() {
        cfg.name = cfg.slug.clone();
    } else {
        cfg.name = cfg.name.trim().to_string();
    }
    cfg.content_root = cfg.content_root.trim().to_string();
    if cfg.content_root.is_empty() {
        return Err("content_root must not be empty".to_string());
    }
    if cfg.default_branch.trim().is_empty() {
        cfg.default_branch = "default".to_string();
    } else {
        cfg.default_branch = cfg.default_branch.trim().to_string();
    }
    cfg.steam_user = cfg.steam_user.trim().to_string();
    cfg.updated_at = release_hub::now_unix_secs();

    save_config(dir, &cfg)?;
    let _ = write_vdf_files(dir, &cfg, None, None, true)?;
    Ok(cfg)
}

pub fn generate_vdf(
    dir: &Path,
    slug_or_app_id: &str,
    desc: Option<&str>,
    branch: Option<&str>,
    preview: bool,
) -> Result<String, String> {
    let cfg = load_app(dir, slug_or_app_id)?.ok_or_else(|| {
        format!(
            "Steam app '{slug_or_app_id}' is not registered. Run: moasis steam init <slug> --app-id <id> --depot-id <id> --content-root <dir>"
        )
    })?;
    let (app_vdf, depot_vdf, effective_branch) =
        write_vdf_files(dir, &cfg, desc, branch, preview)?;
    let steamcmd_bin = find_steamcmd();
    let user_hint = if cfg.steam_user.is_empty() {
        "<steam_username>"
    } else {
        cfg.steam_user.as_str()
    };
    let command_hint = format!(
        "{} +login {} +run_app_build {} +quit",
        steamcmd_bin.as_deref().unwrap_or("steamcmd"),
        user_hint,
        app_vdf.display()
    );
    Ok(format!(
        "{{\"slug\":{},\"app_id\":{},\"depot_id\":{},\"app_vdf\":{},\"depot_vdf\":{},\"preview\":{},\"branch\":{},\"steamcmd_found\":{},\"command_hint\":{}}}",
        json_escape(&cfg.slug),
        json_escape(&cfg.app_id),
        json_escape(&cfg.depot_id),
        json_escape(&app_vdf.to_string_lossy()),
        json_escape(&depot_vdf.to_string_lossy()),
        if preview { "true" } else { "false" },
        json_escape(&effective_branch),
        if steamcmd_bin.is_some() { "true" } else { "false" },
        json_escape(&command_hint)
    ))
}

pub fn partner_url(app_id: &str, page: &str) -> Result<String, String> {
    let clean_id = validate_numeric_id(app_id, "app_id")?;
    let url = match page.trim().to_ascii_lowercase().as_str() {
        "" | "landing" => format!("https://partner.steamgames.com/apps/landing/{clean_id}"),
        "builds" => format!("https://partner.steamgames.com/apps/builds/{clean_id}"),
        "store" => format!("https://partner.steamgames.com/apps/store/{clean_id}"),
        "checklist" => format!("https://partner.steamgames.com/apps/checklist/{clean_id}"),
        "achievements" => format!("https://partner.steamgames.com/apps/achievements/{clean_id}"),
        "community" => format!("https://partner.steamgames.com/apps/community/{clean_id}"),
        other => {
            return Err(format!(
                "Unknown Steamworks page '{other}' (supported: landing, builds, store, checklist, achievements, community)"
            ));
        }
    };
    Ok(url)
}

fn count_files_shallow(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries.flatten().count()
}

pub fn preflight(dir: &Path, slug_or_app_id: &str) -> Result<String, String> {
    let steamcmd_bin = find_steamcmd();
    let cfg_opt = load_app(dir, slug_or_app_id)?;
    let (slug, app_id, depot_id, content_root, registered) = match &cfg_opt {
        Some(cfg) => (
            cfg.slug.clone(),
            cfg.app_id.clone(),
            cfg.depot_id.clone(),
            cfg.content_root.clone(),
            true,
        ),
        None => {
            let numeric = validate_numeric_id(slug_or_app_id, "slug_or_app_id").map_err(|_| {
                format!(
                    "Steam app '{slug_or_app_id}' is not registered and is not a numeric Steam App ID"
                )
            })?;
            (numeric.clone(), numeric, String::new(), String::new(), false)
        }
    };

    let content_exists = !content_root.is_empty() && Path::new(&content_root).is_dir();
    let content_entries = if content_exists {
        count_files_shallow(Path::new(&content_root))
    } else {
        0
    };
    let app_vdf_exists = registered
        && vdf_dir(dir, &slug)
            .join(format!("app_build_{app_id}.vdf"))
            .exists();

    let mut blockers = Vec::new();
    if steamcmd_bin.is_none() {
        blockers.push("steamcmd not installed (run: brew install --cask steamcmd)".to_string());
    }
    if !registered {
        blockers.push("steam app not initialized (run: moasis steam init ...)".to_string());
    } else if !content_exists || content_entries == 0 {
        blockers.push(format!("content_root missing or empty: {content_root}"));
    }

    let landing_url = partner_url(&app_id, "landing")?;
    let builds_url = partner_url(&app_id, "builds")?;
    let store_url = partner_url(&app_id, "store")?;
    let checklist_url = partner_url(&app_id, "checklist")?;

    let mut blockers_json = String::from("[");
    for (idx, b) in blockers.iter().enumerate() {
        if idx > 0 {
            blockers_json.push(',');
        }
        blockers_json.push_str(&json_escape(b));
    }
    blockers_json.push(']');

    Ok(format!(
        "{{\"registered\":{},\"slug\":{},\"app_id\":{},\"depot_id\":{},\"steamcmd_found\":{},\"steamcmd_path\":{},\"content_root\":{},\"content_root_exists\":{},\"content_entries\":{},\"app_vdf_exists\":{},\"ready_for_upload\":{},\"blockers\":{},\"partner_urls\":{{\"landing\":{},\"builds\":{},\"store\":{},\"checklist\":{}}}}}",
        if registered { "true" } else { "false" },
        json_escape(&slug),
        json_escape(&app_id),
        json_escape(&depot_id),
        if steamcmd_bin.is_some() { "true" } else { "false" },
        json_escape(steamcmd_bin.as_deref().unwrap_or("")),
        json_escape(&content_root),
        if content_exists { "true" } else { "false" },
        content_entries,
        if app_vdf_exists { "true" } else { "false" },
        if blockers.is_empty() { "true" } else { "false" },
        blockers_json,
        json_escape(&landing_url),
        json_escape(&builds_url),
        json_escape(&store_url),
        json_escape(&checklist_url)
    ))
}

pub fn open_partner(dir: &Path, slug_or_app_id: &str, page: &str) -> Result<String, String> {
    let app_id = match load_app(dir, slug_or_app_id)? {
        Some(cfg) => cfg.app_id,
        None => validate_numeric_id(slug_or_app_id, "slug_or_app_id")?,
    };
    let url = partner_url(&app_id, page)?;
    let browser_res = threef_browser::navigate(&url)?;
    Ok(format!(
        "{{\"app_id\":{},\"page\":{},\"url\":{},\"browser\":{}}}",
        json_escape(&app_id),
        json_escape(page),
        json_escape(&url),
        browser_res
    ))
}

pub fn upload_build(
    dir: &Path,
    slug_or_app_id: &str,
    desc: Option<&str>,
    branch: Option<&str>,
    preview: bool,
    user_override: Option<&str>,
) -> Result<String, String> {
    let cfg = load_app(dir, slug_or_app_id)?
        .ok_or_else(|| format!("Steam app '{slug_or_app_id}' is not registered"))?;
    let steamcmd_bin = find_steamcmd().ok_or_else(|| {
        "steamcmd is not installed. Install with: brew install --cask steamcmd".to_string()
    })?;
    if !Path::new(&cfg.content_root).is_dir() {
        return Err(format!("content_root does not exist: {}", cfg.content_root));
    }
    let user = user_override
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(cfg.steam_user.as_str());
    if user.is_empty() {
        return Err("Steam username required (--user <name> or set in moasis steam init)".to_string());
    }

    let (app_vdf, _depot_vdf, effective_branch) =
        write_vdf_files(dir, &cfg, desc, branch, preview)?;

    let out = Command::new(&steamcmd_bin)
        .args([
            "+login",
            user,
            "+run_app_build",
            &app_vdf.to_string_lossy(),
            "+quit",
        ])
        .output()
        .map_err(|e| format!("Failed to execute steamcmd ({steamcmd_bin}): {e}"))?;

    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let combined = format!("{stdout}\n{stderr}");

    let rdir = release_hub::release_dir();
    let (job, _) = release_hub::resume_job(&rdir, &cfg.slug, Some("steamcmd"), Some("steam"))?;
    let url = partner_url(&cfg.app_id, "builds")?;
    let status = if out.status.success() {
        if preview {
            "in_progress"
        } else {
            "waiting_user"
        }
    } else if combined.to_ascii_lowercase().contains("guard")
        || combined.to_ascii_lowercase().contains("login")
    {
        "waiting_user"
    } else {
        "blocked"
    };

    let _ = release_hub::checkpoint_job(
        &rdir,
        CheckpointInput {
            job_id: job.job_id.clone(),
            step: Some(if preview {
                "steam-preview-vdf".to_string()
            } else {
                "steam-build-upload".to_string()
            }),
            status: Some(status.to_string()),
            next_action: Some(if out.status.success() {
                "Verify build on Steamworks Partner Builds page and publish store/build"
                    .to_string()
            } else {
                "Resolve steamcmd login/Steam Guard or build error and retry upload".to_string()
            }),
            blocker: Some(if out.status.success() {
                String::new()
            } else {
                format!("steamcmd exited with {:?}", out.status.code())
            }),
            evidence: Some(format!(
                "steamcmd app={} depot={} branch={} preview={} exit={:?}",
                cfg.app_id,
                cfg.depot_id,
                effective_branch,
                preview,
                out.status.code()
            )),
            browser_url: Some(url.clone()),
            expected_revision: Some(job.revision),
            ..Default::default()
        },
    );

    if !out.status.success() {
        let tail: String = combined
            .chars()
            .rev()
            .take(600)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        return Err(format!("steamcmd failed ({:?}): {tail}", out.status.code()));
    }

    Ok(format!(
        "{{\"ok\":true,\"slug\":{},\"app_id\":{},\"branch\":{},\"preview\":{},\"partner_builds_url\":{}}}",
        json_escape(&cfg.slug),
        json_escape(&cfg.app_id),
        json_escape(&effective_branch),
        if preview { "true" } else { "false" },
        json_escape(&url)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "moasis_steam_test_{}_{}_{}",
            name,
            std::process::id(),
            release_hub::now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn test_steam_init_vdf_preflight_and_partner_url() {
        let dir = temp_dir("vdf");
        let content_dir = dir.join("game-build");
        fs::create_dir_all(&content_dir).unwrap();
        fs::write(content_dir.join("game.bin"), b"binary").unwrap();

        let cfg = init_app(
            &dir,
            SteamAppConfig {
                slug: "My Indie Game".to_string(),
                name: "My Indie Game".to_string(),
                app_id: "480".to_string(),
                depot_id: "481".to_string(),
                content_root: content_dir.to_string_lossy().to_string(),
                default_branch: "beta".to_string(),
                steam_user: "example_dev".to_string(),
                updated_at: 0,
            },
        )
        .unwrap();
        assert_eq!(cfg.slug, "my-indie-game");

        let apps = list_apps(&dir).unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].app_id, "480");

        let live_vdf =
            generate_vdf(&dir, "my-indie-game", Some("v1.0 build"), None, false).unwrap();
        assert!(live_vdf.contains("\"preview\":false"));
        assert!(live_vdf.contains("\"branch\":\"beta\""));

        let app_vdf_text =
            fs::read_to_string(vdf_dir(&dir, "my-indie-game").join("app_build_480.vdf")).unwrap();
        assert!(app_vdf_text.contains("\"AppID\" \"480\""));
        assert!(app_vdf_text.contains("\"Preview\" \"0\""));
        assert!(app_vdf_text.contains("\"SetLive\" \"beta\""));
        assert!(app_vdf_text.contains("\"481\""));

        let depot_vdf_text =
            fs::read_to_string(vdf_dir(&dir, "my-indie-game").join("depot_build_481.vdf"))
                .unwrap();
        assert!(depot_vdf_text.contains("\"DepotID\" \"481\""));
        assert!(depot_vdf_text.contains("\"recursive\" \"1\""));

        let pre = preflight(&dir, "480").unwrap();
        assert!(pre.contains("\"registered\":true"));
        assert!(pre.contains("\"content_root_exists\":true"));
        assert!(pre.contains("\"app_vdf_exists\":true"));

        assert_eq!(
            partner_url("480", "builds").unwrap(),
            "https://partner.steamgames.com/apps/builds/480"
        );
        assert!(partner_url("not_digits", "builds").is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
