use std::collections::HashMap;
use std::fs;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;

use crate::error::UksftaError;
use crate::util::{extract_quoted, extract_quoted_tokens};
use crate::workshop_api::{build_client, fetch_published_file_details};

pub const STEAM_APP_ID: &str = "107410";

// --- VDF Metadata ---

#[derive(Debug, Clone, Default)]
pub struct WorkshopItem {
    pub size: u64,
    pub time_updated: u64,
    /// The depot manifest id, or [`crate::workshop_manifest::LEGACY_MANIFEST`]
    /// for an item that predates manifests.
    pub manifest: String,
    /// The newest published manifest id, from `WorkshopItemDetails`. Empty
    /// when the ACF does not record one.
    pub latest_manifest: String,
}

pub fn parse_acf(content: &str) -> HashMap<String, WorkshopItem> {
    let mut items = HashMap::new();
    let mut current_id: Option<String> = None;
    let mut current_item = WorkshopItem::default();
    let mut in_installed = false;
    let mut in_details = false;
    let mut brace_depth = 0;
    let mut details: HashMap<String, String> = HashMap::new();
    let mut details_id: Option<String> = None;

    for line in content.lines() {
        let line = line.trim();

        if line.contains("\"WorkshopItemsInstalled\"") {
            in_installed = true;
            brace_depth = 0;
            continue;
        }

        if line.contains("\"WorkshopItemDetails\"") {
            in_details = true;
            brace_depth = 0;
            continue;
        }

        if in_details {
            if line.starts_with('{') {
                brace_depth += 1;
                continue;
            }
            if line.starts_with('}') {
                brace_depth -= 1;
                if brace_depth == 0 {
                    in_details = false;
                    details_id = None;
                }
                continue;
            }
            if brace_depth == 1 {
                if let Some(val) = extract_quoted(line) {
                    if val.chars().all(|c| c.is_ascii_digit()) {
                        details_id = Some(val);
                    }
                }
            }
            if brace_depth == 2 {
                let tokens = extract_quoted_tokens(line);
                if tokens.len() >= 2 && tokens[0] == "latest_manifest" {
                    if let Some(id) = &details_id {
                        details.insert(id.clone(), tokens[1].clone());
                    }
                }
            }
            continue;
        }

        if in_installed {
            if line.starts_with('{') {
                brace_depth += 1;
                continue;
            }
            if line.starts_with('}') {
                brace_depth -= 1;
                if brace_depth == 0 {
                    // Save last item if any
                    if let Some(id) = &current_id {
                        items.insert(id.clone(), current_item.clone());
                        current_id = None;
                        current_item = WorkshopItem::default();
                    }
                    in_installed = false;
                    continue;
                }
                continue;
            }

            // At depth 1, keys are published IDs
            if brace_depth == 1 {
                if let Some(val) = extract_quoted(line) {
                    if val.chars().all(|c| c.is_ascii_digit()) {
                        // Save previous item
                        if let Some(id) = &current_id {
                            items.insert(id.clone(), current_item.clone());
                        }
                        current_id = Some(val);
                        current_item = WorkshopItem::default();
                    }
                }
            }

            // At depth 2, we're inside an item's fields
            if brace_depth == 2 {
                let tokens = extract_quoted_tokens(line);
                if tokens.len() >= 2 {
                    if tokens[0] == "size" {
                        current_item.size = tokens[1].parse().unwrap_or(0);
                    } else if tokens[0] == "timeupdated" {
                        current_item.time_updated = tokens[1].parse().unwrap_or(0);
                    } else if tokens[0] == "manifest" {
                        current_item.manifest = tokens[1].clone();
                    }
                }
            }
        }
    }

    // Save last item
    if let Some(id) = &current_id {
        items.insert(id.clone(), current_item);
    }

    for (id, latest) in details {
        items.entry(id).or_default().latest_manifest = latest;
    }

    items
}

// --- Steam library discovery ---
//
// We do not guess where Steam libraries live. Steam tells us:
//   - Windows/WSL: HKCU\Software\Valve\Steam -> SteamPath (what Steam itself reads)
//   - Linux:       ~/.steam/steam (a symlink Steam maintains to its real root)
// From that root, libraryfolders.vdf lists every library Steam owns.

fn steam_registry_path() -> Option<PathBuf> {
    // `reg.exe` works on native Windows and inside WSL (Windows interop),
    // so one code path covers both.
    let out = std::process::Command::new("reg")
        .args(["query", r"HKCU\Software\Valve\Steam", "/v", "SteamPath"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().find_map(|line| {
        // Registry output: "    SteamPath    REG_SZ    C:\Program Files (x86)\Steam"
        let rest = line.split_once("REG_SZ")?.1.trim();
        if rest.is_empty() {
            None
        } else {
            Some(PathBuf::from(rest))
        }
    })
}

/// The Steam root to use. `UKSFTA_STEAM_ROOT` names one explicitly, which
/// covers a portable install and lets a test point at a fixture: the
/// platform home lookup cannot be redirected on Windows.
fn steam_root() -> Option<PathBuf> {
    if let Some(root) = std::env::var_os("UKSFTA_STEAM_ROOT") {
        let root = PathBuf::from(root);
        if root.join("steamapps").exists() {
            return Some(root);
        }
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        // Windows registry path (also reachable from WSL via interop).
        if let Some(p) = steam_registry_path() {
            // In WSL, a Windows path like C:\... maps to /mnt/c/...
            #[cfg(target_os = "linux")]
            if let Some(mapped) = wsl_map_windows_path(&p) {
                return Some(mapped);
            }
            #[cfg(target_os = "windows")]
            return Some(p);
        }
    }

    #[cfg(target_os = "windows")]
    {
        // A Steam install that the registry does not name, for example a
        // portable copy, still keeps the layout the client reads.
        let home = dirs::home_dir()?;
        let candidate = home.join(".steam").join("steam");
        if candidate.join("steamapps").exists() {
            return Some(candidate);
        }
    }

    #[cfg(target_os = "linux")]
    {
        let home = dirs::home_dir()?;
        // Steam maintains ~/.steam/steam as a symlink to its real root.
        let candidates = [home.join(".steam/steam"), home.join(".local/share/Steam")];
        for c in candidates {
            if c.join("steamapps").exists() {
                return Some(c);
            }
        }
    }

    None
}

/// Maps a Windows path (C:\foo) to its WSL mount (/mnt/c/foo).
#[cfg(target_os = "linux")]
fn wsl_map_windows_path(win: &Path) -> Option<PathBuf> {
    let s = win.to_str()?;
    // Expect "<drive>:\\<rest>"
    let drive = s.as_bytes().first()?.to_ascii_lowercase() as char;
    if !drive.is_ascii_alphabetic() {
        return None;
    }
    let rest = s.get(2..)?.trim_start_matches('\\');
    let mut mapped = PathBuf::from("/mnt");
    mapped.push(drive.to_string());
    mapped.push(rest.replace('\\', "/"));
    Some(mapped)
}

pub fn find_steam_library_folders() -> Vec<PathBuf> {
    let mut folders = Vec::new();

    if let Some(root) = steam_root() {
        // Steam's authoritative library list.
        for vdf_path in [
            root.join("config/libraryfolders.vdf"),
            root.join("steamapps/libraryfolders.vdf"), // fallback
        ] {
            if let Ok(content) = fs::read_to_string(&vdf_path) {
                parse_libraryfolders_vdf(&content, &mut folders);
            }
        }

        // The root's own steamapps dir.
        let steamapps = root.join("steamapps");
        if steamapps.exists() && !folders.contains(&steamapps) {
            folders.push(steamapps);
        }
    }

    folders
}

fn parse_libraryfolders_vdf(content: &str, folders: &mut Vec<PathBuf>) {
    for line in content.lines() {
        let line = line.trim();
        // VDF lines: "path" "C:\SteamLibrary"  -> value is the SECOND quoted token
        let tokens = extract_quoted_tokens(line);
        if tokens.len() >= 2 && tokens[0] == "path" {
            let steamapps = PathBuf::from(&tokens[1]).join("steamapps");
            if !folders.contains(&steamapps) {
                folders.push(steamapps);
            }
        }
    }
}

pub fn find_all_workshop_caches() -> Vec<PathBuf> {
    let folders = find_steam_library_folders();
    let mut caches = Vec::new();
    for folder in folders {
        let cache = folder.join("workshop/content").join(STEAM_APP_ID);
        if cache.exists() {
            caches.push(cache);
        }
    }
    caches
}

/// Find a mod folder by Workshop id across the given caches. The first
/// cache that holds the id wins.
pub fn find_mod_in_caches(caches: &[PathBuf], id: &str) -> Option<PathBuf> {
    caches
        .iter()
        .map(|cache| cache.join(id))
        .find(|path| path.exists())
}

/// Load Workshop item metadata (size, time_updated) from every Steam
/// library's appworkshop ACF. An id present in more than one library keeps
/// the last value seen.
pub fn load_workshop_items() -> HashMap<String, WorkshopItem> {
    let mut items = HashMap::new();
    for cache in find_all_workshop_caches() {
        // cache = .../workshop/content/107410
        if let Some(workshop_dir) = cache.parent().and_then(|p| p.parent()) {
            let acf = workshop_dir.join(format!("appworkshop_{}.acf", STEAM_APP_ID));
            if let Ok(content) = fs::read_to_string(&acf) {
                items.extend(parse_acf(&content));
            }
        }
    }
    items
}

/// Fetch Workshop item sizes in bytes for the given ids via the keyless
/// GetPublishedFileDetails API. Batches of 100 are handled by the shared
/// API helper. Only ids the API reports as available are returned.
pub fn fetch_workshop_sizes(ids: &[String]) -> HashMap<String, u64> {
    let mut sizes = HashMap::new();
    if ids.is_empty() {
        return sizes;
    }

    let client = build_client();
    match fetch_published_file_details(ids, &client) {
        Ok(details) => {
            for detail in details {
                if detail.result == 1 {
                    if let Ok(size) = detail.file_size.parse::<u64>() {
                        sizes.insert(detail.publishedfileid, size);
                    }
                }
            }
        }
        Err(e) => {
            let label = if matches!(e, UksftaError::Parse(_)) {
                "failed to parse Workshop size response"
            } else {
                "failed to fetch Workshop sizes"
            };
            eprintln!("Warning: {}: {}", label, e);
        }
    }
    sizes
}
