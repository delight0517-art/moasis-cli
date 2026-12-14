use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::release_hub::{now_unix_secs, release_dir, sanitize_id};
use crate::{extract_json_string_field, extract_json_u64_field, json_escape};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub id: String,
    pub app: String,
    pub kind: String,
    pub status: String,
    pub platform: String,
    pub order: u64,
    pub width: u64,
    pub height: u64,
    pub caption: String,
    pub sha256: String,
    pub vault_path: String,
    pub source_path: String,
    pub updated_at: u64,
}

pub fn assets_root_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("MOASIS_ASSETS_DIR") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    release_dir()
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("release-assets")
}

pub fn app_assets_dir(app: &str) -> Result<PathBuf, String> {
    let safe_app = sanitize_id(app)?;
    Ok(assets_root_dir().join(safe_app))
}

fn manifest_path(app_dir: &Path) -> PathBuf {
    app_dir.join("manifest.jsonl")
}

fn originals_dir(app_dir: &Path) -> PathBuf {
    app_dir.join("originals")
}

fn acquire_manifest_lock(app_dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(app_dir)
        .map_err(|e| format!("Failed to create assets dir {}: {e}", app_dir.display()))?;
    let lock_path = app_dir.join(".manifest.lock");
    for attempt in 0..40 {
        match OpenOptions::new().write(true).create_new(true).open(&lock_path) {
            Ok(mut f) => {
                let _ = writeln!(f, "pid={}", std::process::id());
                return Ok(lock_path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if attempt == 39 {
                    return Err(format!(
                        "Timed out acquiring asset manifest lock at {}",
                        lock_path.display()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => {
                return Err(format!(
                    "Failed to create asset manifest lock at {}: {e}",
                    lock_path.display()
                ));
            }
        }
    }
    Err("Failed to acquire asset manifest lock".to_string())
}

struct LockGuard(PathBuf);

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn fnv1a_fallback_hex(bytes: &[u8]) -> String {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0xaf63bd4c8601b7df;
    for (idx, &b) in bytes.iter().enumerate() {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 ^= u64::from(b).wrapping_add((idx as u64) & 0xff);
        h2 = h2.wrapping_mul(0x100000001b3);
    }
    format!("{h1:016x}{h2:016x}")
}

fn compute_sha256(path: &Path) -> Result<String, String> {
    if cfg!(target_os = "windows") {
        if let Ok(out) = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "(Get-FileHash -Algorithm SHA256 -LiteralPath $env:MOASIS_HASH_PATH).Hash.ToLower()",
            ])
            .env("MOASIS_HASH_PATH", path)
            .output()
        {
            if out.status.success() {
                let hex = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Ok(hex);
                }
            }
        }
    } else if let Ok(out) = Command::new("/usr/bin/shasum")
        .arg("-a")
        .arg("256")
        .arg(path)
        .output()
    {
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout);
            if let Some(hex) = line.split_whitespace().next() {
                if hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Ok(hex.to_ascii_lowercase());
                }
            }
        }
    }
    let bytes = fs::read(path)
        .map_err(|e| format!("Failed to read image for hashing {}: {e}", path.display()))?;
    Ok(fnv1a_fallback_hex(&bytes))
}

fn parse_png_dimensions(bytes: &[u8]) -> Option<(u64, u64)> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some((u64::from(w), u64::from(h)))
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Option<(u64, u64)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 9 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = bytes[i + 1];
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
        if matches!(marker, 0xC0 | 0xC1 | 0xC2 | 0xC3) && i + 8 < bytes.len() {
            let h = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]);
            let w = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]);
            return Some((u64::from(w), u64::from(h)));
        }
        if seg_len < 2 {
            break;
        }
        i += 2 + seg_len;
    }
    None
}

fn detect_dimensions(path: &Path) -> (u64, u64) {
    if let Ok(mut f) = File::open(path) {
        let mut buf = vec![0u8; 65536];
        if let Ok(n) = f.read(&mut buf) {
            let slice = &buf[..n];
            if let Some(dim) = parse_png_dimensions(slice).or_else(|| parse_jpeg_dimensions(slice))
            {
                return dim;
            }
        }
    }
    if let Ok(out) = Command::new("/usr/bin/sips")
        .arg("-g")
        .arg("pixelWidth")
        .arg("-g")
        .arg("pixelHeight")
        .arg(path)
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut w = 0u64;
            let mut h = 0u64;
            for line in text.lines() {
                let trimmed = line.trim();
                if let Some(val) = trimmed.strip_prefix("pixelWidth:") {
                    w = val.trim().parse().unwrap_or(0);
                } else if let Some(val) = trimmed.strip_prefix("pixelHeight:") {
                    h = val.trim().parse().unwrap_or(0);
                }
            }
            if w > 0 && h > 0 {
                return (w, h);
            }
        }
    }
    (0, 0)
}

fn normalize_kind(raw: &str) -> Result<String, String> {
    let val = raw.trim().to_ascii_lowercase();
    match val.as_str() {
        "screenshot" | "icon" | "feature_graphic" | "banner" => Ok(val),
        _ => Err(format!(
            "Unsupported asset kind '{raw}' (expected screenshot, icon, feature_graphic, or banner)"
        )),
    }
}

fn normalize_status(raw: &str) -> Result<String, String> {
    let val = raw.trim().to_ascii_lowercase();
    match val.as_str() {
        "approved" | "backup" | "rejected" => Ok(val),
        _ => Err(format!(
            "Unsupported asset status '{raw}' (expected approved, backup, or rejected)"
        )),
    }
}

fn normalize_platform(raw: &str) -> Result<String, String> {
    let val = raw.trim().to_ascii_lowercase();
    match val.as_str() {
        "all" | "ios" | "android" | "macos" | "steam" => Ok(val),
        _ => Err(format!(
            "Unsupported asset platform '{raw}' (expected all, ios, android, macos, or steam)"
        )),
    }
}

fn asset_to_json(a: &ReleaseAsset) -> String {
    format!(
        "{{\"id\":{},\"app\":{},\"kind\":{},\"status\":{},\"platform\":{},\"order\":{},\"width\":{},\"height\":{},\"caption\":{},\"sha256\":{},\"vault_path\":{},\"source_path\":{},\"updated_at\":{}}}",
        json_escape(&a.id),
        json_escape(&a.app),
        json_escape(&a.kind),
        json_escape(&a.status),
        json_escape(&a.platform),
        a.order,
        a.width,
        a.height,
        json_escape(&a.caption),
        json_escape(&a.sha256),
        json_escape(&a.vault_path),
        json_escape(&a.source_path),
        a.updated_at,
    )
}

fn parse_asset_line(line: &str) -> Option<ReleaseAsset> {
    let id = extract_json_string_field(line, "id")?;
    let app = extract_json_string_field(line, "app")?;
    Some(ReleaseAsset {
        id,
        app,
        kind: extract_json_string_field(line, "kind").unwrap_or_else(|| "screenshot".to_string()),
        status: extract_json_string_field(line, "status")
            .unwrap_or_else(|| "approved".to_string()),
        platform: extract_json_string_field(line, "platform").unwrap_or_else(|| "all".to_string()),
        order: extract_json_u64_field(line, "order").unwrap_or(100),
        width: extract_json_u64_field(line, "width").unwrap_or(0),
        height: extract_json_u64_field(line, "height").unwrap_or(0),
        caption: extract_json_string_field(line, "caption").unwrap_or_default(),
        sha256: extract_json_string_field(line, "sha256").unwrap_or_default(),
        vault_path: extract_json_string_field(line, "vault_path").unwrap_or_default(),
        source_path: extract_json_string_field(line, "source_path").unwrap_or_default(),
        updated_at: extract_json_u64_field(line, "updated_at").unwrap_or(0),
    })
}

fn read_manifest_locked(app_dir: &Path) -> Result<Vec<ReleaseAsset>, String> {
    let mpath = manifest_path(app_dir);
    if !mpath.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&mpath)
        .map_err(|e| format!("Failed to read asset manifest {}: {e}", mpath.display()))?;
    let mut items = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(item) = parse_asset_line(trimmed) {
            items.push(item);
        }
    }
    Ok(items)
}

fn write_manifest_locked(app_dir: &Path, items: &[ReleaseAsset]) -> Result<(), String> {
    let mpath = manifest_path(app_dir);
    let tmp = app_dir.join(format!(".manifest.{}.tmp", std::process::id()));
    let mut content = String::new();
    for item in items {
        content.push_str(&asset_to_json(item));
        content.push('\n');
    }
    fs::write(&tmp, content)
        .map_err(|e| format!("Failed to write temp asset manifest {}: {e}", tmp.display()))?;
    fs::rename(&tmp, &mpath)
        .map_err(|e| format!("Failed to commit asset manifest {}: {e}", mpath.display()))
}

pub fn list_assets(
    app: &str,
    kind_filter: Option<&str>,
    status_filter: Option<&str>,
    platform_filter: Option<&str>,
) -> Result<Vec<ReleaseAsset>, String> {
    let app_dir = app_assets_dir(app)?;
    let mut items = read_manifest_locked(&app_dir)?;
    if let Some(k) = kind_filter.filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("all"))
    {
        let nk = normalize_kind(k)?;
        items.retain(|a| a.kind == nk);
    }
    if let Some(st) =
        status_filter.filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("all"))
    {
        let nst = normalize_status(st)?;
        items.retain(|a| a.status == nst);
    }
    if let Some(pf) =
        platform_filter.filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("all"))
    {
        let npf = normalize_platform(pf)?;
        items.retain(|a| a.platform == "all" || a.platform == npf);
    }
    items.sort_by_key(|a| (a.order, a.updated_at, a.id.clone()));
    Ok(items)
}

pub fn register_asset(
    app: &str,
    source_path: &str,
    id: Option<&str>,
    kind: Option<&str>,
    status: Option<&str>,
    platform: Option<&str>,
    caption: Option<&str>,
    order: Option<u64>,
) -> Result<ReleaseAsset, String> {
    let safe_app = sanitize_id(app)?;
    let src = Path::new(source_path.trim());
    if !src.is_file() {
        return Err(format!("Source asset file not found: {}", src.display()));
    }
    let nkind = normalize_kind(kind.unwrap_or("screenshot"))?;
    let nstatus = normalize_status(status.unwrap_or("approved"))?;
    let nplatform = normalize_platform(platform.unwrap_or("all"))?;

    let app_dir = app_assets_dir(&safe_app)?;
    let orig_dir = originals_dir(&app_dir);
    fs::create_dir_all(&orig_dir)
        .map_err(|e| format!("Failed to create originals dir {}: {e}", orig_dir.display()))?;

    let lock = LockGuard(acquire_manifest_lock(&app_dir)?);
    let mut items = read_manifest_locked(&app_dir)?;

    let sha256 = compute_sha256(src)?;
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "png".to_string());
    let short_hash = &sha256[..sha256.len().min(12)];

    let chosen_id = match id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => sanitize_id(custom)?,
        None => format!("{safe_app}-{nkind}-{short_hash}"),
    };

    let vault_path = if let Some(existing) = items.iter().find(|a| a.sha256 == sha256) {
        let vp = PathBuf::from(&existing.vault_path);
        if vp.is_file() {
            existing.vault_path.clone()
        } else {
            let dest = orig_dir.join(format!("{chosen_id}.{ext}"));
            fs::copy(src, &dest)
                .map_err(|e| format!("Failed to copy asset to {}: {e}", dest.display()))?;
            dest.display().to_string()
        }
    } else {
        let dest = orig_dir.join(format!("{chosen_id}.{ext}"));
        fs::copy(src, &dest)
            .map_err(|e| format!("Failed to copy asset to {}: {e}", dest.display()))?;
        dest.display().to_string()
    };

    let (width, height) = detect_dimensions(Path::new(&vault_path));
    let default_caption = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&chosen_id)
        .to_string();
    let final_caption = caption
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&default_caption)
        .to_string();
    let next_order = order.unwrap_or_else(|| {
        items
            .iter()
            .map(|a| a.order)
            .max()
            .map(|m| m + 1)
            .unwrap_or(1)
    });
    let now = now_unix_secs();

    let updated = if let Some(existing) = items
        .iter_mut()
        .find(|a| a.id == chosen_id || a.sha256 == sha256)
    {
        existing.kind = nkind;
        existing.status = nstatus;
        existing.platform = nplatform;
        if let Some(o) = order {
            existing.order = o;
        }
        if width > 0 {
            existing.width = width;
            existing.height = height;
        }
        if caption.is_some() {
            existing.caption = final_caption;
        }
        existing.vault_path = vault_path;
        existing.source_path = src.display().to_string();
        existing.updated_at = now;
        existing.clone()
    } else {
        let entry = ReleaseAsset {
            id: chosen_id,
            app: safe_app,
            kind: nkind,
            status: nstatus,
            platform: nplatform,
            order: next_order,
            width,
            height,
            caption: final_caption,
            sha256,
            vault_path,
            source_path: src.display().to_string(),
            updated_at: now,
        };
        items.push(entry.clone());
        entry
    };

    write_manifest_locked(&app_dir, &items)?;
    drop(lock);
    Ok(updated)
}

pub fn curate_asset(
    app: &str,
    id: &str,
    status: Option<&str>,
    kind: Option<&str>,
    platform: Option<&str>,
    caption: Option<&str>,
    order: Option<u64>,
) -> Result<ReleaseAsset, String> {
    let app_dir = app_assets_dir(app)?;
    let lock = LockGuard(acquire_manifest_lock(&app_dir)?);
    let mut items = read_manifest_locked(&app_dir)?;
    let target_id = sanitize_id(id)?;
    let item = items
        .iter_mut()
        .find(|a| a.id == target_id)
        .ok_or_else(|| format!("Asset '{target_id}' not found for app '{app}'"))?;

    if let Some(st) = status {
        item.status = normalize_status(st)?;
    }
    if let Some(k) = kind {
        item.kind = normalize_kind(k)?;
    }
    if let Some(pf) = platform {
        item.platform = normalize_platform(pf)?;
    }
    if let Some(cap) = caption {
        item.caption = cap.trim().to_string();
    }
    if let Some(ord) = order {
        item.order = ord;
    }
    item.updated_at = now_unix_secs();
    let cloned = item.clone();
    write_manifest_locked(&app_dir, &items)?;
    drop(lock);
    Ok(cloned)
}

pub fn assets_list_to_json(app: &str, items: &[ReleaseAsset]) -> String {
    let approved = items.iter().filter(|a| a.status == "approved").count();
    let backup = items.iter().filter(|a| a.status == "backup").count();
    let rejected = items.iter().filter(|a| a.status == "rejected").count();
    let vault_dir = app_assets_dir(app)
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let list: Vec<String> = items.iter().map(asset_to_json).collect();
    format!(
        "{{\"ok\":true,\"app\":{},\"vault_dir\":{},\"count\":{},\"approved_count\":{},\"backup_count\":{},\"rejected_count\":{},\"assets\":[{}]}}",
        json_escape(app),
        json_escape(&vault_dir),
        items.len(),
        approved,
        backup,
        rejected,
        list.join(",")
    )
}

#[derive(Debug, Clone, Copy)]
struct TargetSpec {
    name: &'static str,
    kind: &'static str,
    platform: &'static str,
    width: u64,
    height: u64,
    min_recommended: usize,
    max_allowed: usize,
}

fn target_spec(raw: &str) -> Result<TargetSpec, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ios_6_7" | "ios" => Ok(TargetSpec {
            name: "ios_6_7",
            kind: "screenshot",
            platform: "ios",
            width: 1290,
            height: 2796,
            min_recommended: 1,
            max_allowed: 10,
        }),
        "ios_6_5" => Ok(TargetSpec {
            name: "ios_6_5",
            kind: "screenshot",
            platform: "ios",
            width: 1284,
            height: 2778,
            min_recommended: 1,
            max_allowed: 10,
        }),
        "android_phone" | "android" => Ok(TargetSpec {
            name: "android_phone",
            kind: "screenshot",
            platform: "android",
            width: 1080,
            height: 2340,
            min_recommended: 2,
            max_allowed: 8,
        }),
        "android_icon" => Ok(TargetSpec {
            name: "android_icon",
            kind: "icon",
            platform: "android",
            width: 512,
            height: 512,
            min_recommended: 1,
            max_allowed: 1,
        }),
        "android_feature" => Ok(TargetSpec {
            name: "android_feature",
            kind: "feature_graphic",
            platform: "android",
            width: 1024,
            height: 500,
            min_recommended: 1,
            max_allowed: 1,
        }),
        _ => Err(format!(
            "Unsupported target '{raw}' (expected ios_6_7, ios_6_5, android_phone, android_icon, android_feature)"
        )),
    }
}

fn resize_with_python_pillow(src: &Path, dest: &Path, width: u64, height: u64) -> Result<(), String> {
    let py_script = r#"
import sys
from PIL import Image, ImageOps
src, dst, tw, th = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
img = ImageOps.exif_transpose(Image.open(src)).convert("RGBA")
w, h = img.size
scale = min(tw / w, th / h)
nw, nh = max(1, int(round(w * scale))), max(1, int(round(h * scale)))
resized = img.resize((nw, nh), Image.Resampling.LANCZOS)
bg_pixel = resized.getpixel((0, 0))[:3] + (255,)
canvas = Image.new("RGBA", (tw, th), bg_pixel)
canvas.paste(resized, ((tw - nw) // 2, (th - nh) // 2), resized)
canvas.convert("RGB").save(dst, "PNG", optimize=True)
"#;
    let py_bins = if cfg!(target_os = "windows") {
        ["python", "python3", "py"]
    } else {
        ["python3", "python", "py"]
    };
    let mut last_err = String::new();
    for bin in py_bins {
        match Command::new(bin)
            .arg("-c")
            .arg(py_script)
            .arg(src)
            .arg(dest)
            .arg(width.to_string())
            .arg(height.to_string())
            .output()
        {
            Ok(out) if out.status.success() => return Ok(()),
            Ok(out) => {
                last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
    }
    Err(format!("python image resize failed: {last_err}"))
}

fn resize_with_native_fallback(
    src: &Path,
    dest: &Path,
    width: u64,
    height: u64,
) -> Result<(), String> {
    if cfg!(target_os = "windows") {
        let ps = r#"
Add-Type -AssemblyName System.Drawing
$src = [System.Drawing.Image]::FromFile($env:MOASIS_IMG_SRC)
$tw = [int]$env:MOASIS_IMG_W
$th = [int]$env:MOASIS_IMG_H
$scale = [Math]::Min($tw / $src.Width, $th / $src.Height)
$nw = [Math]::Max(1, [int][Math]::Round($src.Width * $scale))
$nh = [Math]::Max(1, [int][Math]::Round($src.Height * $scale))
$bmp = New-Object System.Drawing.Bitmap($tw, $th)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
$g.Clear([System.Drawing.Color]::FromArgb(245, 248, 246))
$g.DrawImage($src, [int](($tw - $nw) / 2), [int](($th - $nh) / 2), $nw, $nh)
$bmp.Save($env:MOASIS_IMG_DST, [System.Drawing.Imaging.ImageFormat]::Png)
$g.Dispose(); $bmp.Dispose(); $src.Dispose()
"#;
        let out = Command::new("powershell")
            .args(["-NoProfile", "-Command", ps])
            .env("MOASIS_IMG_SRC", src)
            .env("MOASIS_IMG_DST", dest)
            .env("MOASIS_IMG_W", width.to_string())
            .env("MOASIS_IMG_H", height.to_string())
            .output()
            .map_err(|e| format!("Failed to invoke Windows System.Drawing fallback: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "Windows image resize failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        return Ok(());
    }
    let out = Command::new("/usr/bin/sips")
        .arg("-s")
        .arg("format")
        .arg("png")
        .arg("-z")
        .arg(height.to_string())
        .arg(width.to_string())
        .arg(src)
        .arg("--out")
        .arg(dest)
        .output()
        .map_err(|e| format!("Failed to invoke sips: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "sips failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// Export only up to `limit` curated `approved` assets sized cleanly for the target store slot.
pub fn prepare_assets_for_target(
    app: &str,
    target: &str,
    output_dir: Option<&str>,
    limit: Option<u64>,
    overwrite: bool,
) -> Result<String, String> {
    let spec = target_spec(target)?;
    let app_dir = app_assets_dir(app)?;
    let candidates = list_assets(app, Some(spec.kind), Some("approved"), Some(spec.platform))?;
    let max_take = limit
        .map(|v| (v as usize).max(1))
        .unwrap_or(spec.max_allowed)
        .min(spec.max_allowed);

    let out_dir = match output_dir.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => PathBuf::from(custom),
        None => app_dir.join("prepared").join(spec.name),
    };
    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("Failed to create output dir {}: {e}", out_dir.display()))?;

    let mut chosen = Vec::new();
    let mut seen_hashes = HashSet::new();
    for asset in candidates {
        if !Path::new(&asset.vault_path).is_file() {
            continue;
        }
        if !seen_hashes.insert(asset.sha256.clone()) {
            continue;
        }
        chosen.push(asset);
        if chosen.len() >= max_take {
            break;
        }
    }

    let mut prepared_entries = Vec::new();
    for (idx, asset) in chosen.iter().enumerate() {
        let filename = format!("{}_{}_{:02}.png", sanitize_id(app)?, spec.name, idx + 1);
        let dest = out_dir.join(&filename);
        let already_valid = if !overwrite && dest.is_file() {
            let (dw, dh) = detect_dimensions(&dest);
            dw == spec.width && dh == spec.height
        } else {
            false
        };

        let status_label = if already_valid {
            "reused"
        } else {
            let src = Path::new(&asset.vault_path);
            let (sw, sh) = detect_dimensions(src);
            if sw == spec.width && sh == spec.height && dest.extension() == src.extension() {
                fs::copy(src, &dest)
                    .map_err(|e| format!("Failed to copy asset to {}: {e}", dest.display()))?;
                "copied"
            } else {
                if resize_with_python_pillow(src, &dest, spec.width, spec.height).is_err() {
                    resize_with_native_fallback(src, &dest, spec.width, spec.height)?;
                }
                "generated"
            }
        };

        let (fw, fh) = detect_dimensions(&dest);
        prepared_entries.push(format!(
            "{{\"index\":{},\"asset_id\":{},\"caption\":{},\"path\":{},\"width\":{},\"height\":{},\"action\":{}}}",
            idx + 1,
            json_escape(&asset.id),
            json_escape(&asset.caption),
            json_escape(&dest.display().to_string()),
            fw,
            fh,
            json_escape(status_label)
        ));
    }

    let warning = if chosen.len() < spec.min_recommended {
        format!(
            "Need at least {} approved '{}' asset(s) for {}; currently found {}.",
            spec.min_recommended,
            spec.kind,
            spec.name,
            chosen.len()
        )
    } else {
        String::new()
    };

    Ok(format!(
        "{{\"ok\":true,\"app\":{},\"target\":{},\"output_dir\":{},\"required_width\":{},\"required_height\":{},\"prepared_count\":{},\"min_recommended\":{},\"warning\":{},\"files\":[{}]}}",
        json_escape(app),
        json_escape(spec.name),
        json_escape(&out_dir.display().to_string()),
        spec.width,
        spec.height,
        prepared_entries.len(),
        spec.min_recommended,
        json_escape(&warning),
        prepared_entries.join(",")
    ))
}

/// Prepare multiple store targets in parallel for one app using `std::thread::scope`.
pub fn prepare_all_targets(
    app: &str,
    targets_csv: Option<&str>,
    limit: Option<u64>,
    overwrite: bool,
) -> Result<String, String> {
    let defaults = ["ios_6_7", "android_phone", "android_icon", "android_feature"];
    let target_list: Vec<String> = match targets_csv.map(str::trim).filter(|s| !s.is_empty()) {
        Some(csv) => csv
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        None => defaults.iter().map(|s| s.to_string()).collect(),
    };
    if target_list.is_empty() {
        return Err("At least one target must be specified".to_string());
    }

    let results: Vec<Result<String, String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = target_list
            .iter()
            .map(|target| {
                scope.spawn(move || {
                    prepare_assets_for_target(app, target, None, limit, overwrite)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err("Worker thread panicked".to_string())))
            .collect()
    });

    let mut target_jsons = Vec::new();
    for (target, res) in target_list.iter().zip(results.into_iter()) {
        match res {
            Ok(json) => target_jsons.push(json),
            Err(err) => target_jsons.push(format!(
                "{{\"ok\":false,\"target\":{},\"error\":{}}}",
                json_escape(target),
                json_escape(&err)
            )),
        }
    }

    Ok(format!(
        "{{\"ok\":true,\"app\":{},\"targets\":[{}]}}",
        json_escape(app),
        target_jsons.join(",")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    fn asset_env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn write_tiny_png(path: &Path, w: u32, h: u32, salt: u8) {
        let mut data = Vec::new();
        data.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&w.to_be_bytes());
        data.extend_from_slice(&h.to_be_bytes());
        data.push(8);
        data.push(2);
        data.push(0);
        data.push(0);
        data.push(0);
        data.extend_from_slice(&[salt, 0, 0, 0]);
        fs::write(path, data).unwrap();
    }

    #[test]
    fn register_curate_and_prepare_assets_dedups_and_filters() {
        let _guard = asset_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let temp = std::env::temp_dir().join(format!(
            "moasis_assets_test_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).unwrap();
        std::env::set_var("MOASIS_ASSETS_DIR", temp.join("vault"));

        let shot1 = temp.join("shot1.png");
        let shot2 = temp.join("shot2.png");
        write_tiny_png(&shot1, 1290, 2796, 1);
        write_tiny_png(&shot2, 1290, 2796, 2);

        let a1 = register_asset(
            "detox",
            shot1.to_str().unwrap(),
            Some("shot-home"),
            Some("screenshot"),
            Some("approved"),
            Some("ios"),
            Some("Home blocking view"),
            Some(1),
        )
        .unwrap();
        assert_eq!(a1.width, 1290);
        assert_eq!(a1.height, 2796);

        let a2 = register_asset(
            "detox",
            shot2.to_str().unwrap(),
            Some("shot-feed"),
            Some("screenshot"),
            Some("backup"),
            Some("ios"),
            Some("Third-party feed"),
            Some(2),
        )
        .unwrap();
        assert_eq!(a2.status, "backup");

        // Re-registering identical file reuses entry rather than duplicating
        let a1_dup = register_asset(
            "detox",
            shot1.to_str().unwrap(),
            None,
            Some("screenshot"),
            Some("approved"),
            Some("ios"),
            Some("Home blocking view updated"),
            None,
        )
        .unwrap();
        assert_eq!(a1_dup.id, "shot-home");

        let all = list_assets("detox", None, None, None).unwrap();
        assert_eq!(all.len(), 2);

        // Prepare exports only 'approved' assets
        let out_dir = temp.join("out_ios");
        let prep_json = prepare_assets_for_target(
            "detox",
            "ios_6_7",
            Some(out_dir.to_str().unwrap()),
            Some(4),
            false,
        )
        .unwrap();
        assert!(prep_json.contains("\"prepared_count\":1"));
        assert!(out_dir.join("detox_ios_6_7_01.png").is_file());

        // Curate backup -> approved increments exportable set
        let promoted =
            curate_asset("detox", "shot-feed", Some("approved"), None, None, None, Some(2))
                .unwrap();
        assert_eq!(promoted.status, "approved");

        std::env::remove_var("MOASIS_ASSETS_DIR");
        let _ = fs::remove_dir_all(&temp);
    }
}
