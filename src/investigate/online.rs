//! The investigate phase: local origin block, then online resolution.
//!
//! The local block is byte-compatible with the pre-v2 output: it maps each
//! examined PBO to a cached Workshop folder and prints `[UNKNOWN]`,
//! `[RESOLVED]` or `[PACK]`. Only `--online` adds identity resolution, and
//! only a confirmed match prints a Workshop title.
//!
//! Every resolution is written to the identity store, so `--report`
//! prints the same lines offline from the same decisions.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::bikey::scan_bikey_names;
use super::evidence::{EvidencePool, PoolBuilder};
use super::http::{LiveHttp, RateLimiter};
use super::identity::{extract_identity_from, IdentityEvidence};
use super::keyed::{KeyedSearch, LiveKeyedSearch};
use super::plan::build_corpus_stats_many;
use super::r#match::{Resolution, ResolutionStatus};
use super::render::{render_all, render_progress, render_resolution, render_summary, summary_of};
use super::resolve::{
    resolve_all, split_fresh_with, KeyedReport, PboResolution, Progress, ResolveContext, SeenItem,
};
use super::store::{
    load_store, now_secs, record_run, report_resolutions, save_store, store_path, IdentityStore,
};
use super::visibility::check_workshop_visibility;
use crate::error::UksftaError;
use crate::lock::load_lock;
use crate::origin::{
    build_mod_dirs, build_pbo_index, resolve_pbo_from_index, self_workshop_id, ModDir,
    ResolvedOrigin,
};
use crate::pbo::{get_mod_metadata, pbo_fingerprint, pbo_prefix, PboContent};
use crate::pbo_hashes::PboHashes;
use crate::steam::find_all_workshop_caches;
use crate::util::{
    find_pbos, paint, sanitize_for_terminal, stdout_is_tty, workshop_url, C_GREEN, C_RED, C_YELLOW,
};
use crate::workshop_manifest::WorkshopIndex;

/// Trace the Workshop origin of untracked PBOs in addons/, then, when
/// `online` is set, resolve each PBO's identity and print one line per PBO.
///
/// `report` without `online` renders the stored decisions and needs no
/// network. `report` with `online` resolves, saves, then prints the same
/// lines the store now holds.
pub fn investigate(
    all: bool,
    online: bool,
    report: bool,
    steam_search: bool,
    refresh: bool,
) -> Result<(), UksftaError> {
    if report && !online {
        return investigate_report();
    }

    // A missing or refused key is a configuration fault. It is read before
    // any output, and the keyless path is never used in its place.
    let keyed = if steam_search {
        Some(LiveKeyedSearch::from_env().map_err(|error| UksftaError::Input(error.message()))?)
    } else {
        None
    };

    let local = local_pass(all, true)?;
    if local.results.is_empty() {
        println!("No untracked PBOs in addons/.");
        return Ok(());
    }

    // Report
    let use_colour = stdout_is_tty();
    println!("Untracked PBO Investigation:");
    println!("  {} PBO(s) examined", local.results.len());
    local.print_updates();
    let unknown_count = local.print_lines(use_colour);
    if unknown_count > 0 {
        let names: Vec<&str> = local.reasons.keys().map(String::as_str).collect();
        local.print_why(&names, use_colour);
    }

    if !online {
        return Ok(());
    }

    let examined: Vec<(String, PathBuf)> = local
        .results
        .iter()
        .map(|(name, path, _)| (name.clone(), path.clone()))
        .collect();
    check_workshop_visibility(&local.results);
    let source = keyed.as_ref().map(|search| search as &dyn KeyedSearch);
    resolve_identities(
        &examined,
        &local.hash_hits,
        Path::new("addons"),
        &local.mod_dirs,
        use_colour,
        source,
        OnlineOptions {
            refresh,
            self_id: local.excluded.as_deref(),
        },
    )?;
    Ok(())
}

/// The local half of an investigation: prefix origin, then content-hash
/// confirmation against the depot manifest index, for every examined PBO.
///
/// `investigate` prints these lines and then resolves identities online.
/// `--report` prints the same lines offline, so the two never disagree
/// about a file the local caches can place.
struct LocalPass {
    results: Vec<(String, PathBuf, Option<ResolvedOrigin>)>,
    /// PBO name -> the excluded pack that is its only publisher.
    pack_only: HashMap<String, String>,
    /// PBO name -> why the local pass could not place it.
    reasons: HashMap<String, Unresolved>,
    mod_dirs: Vec<ModDir>,
    manifest_index: Option<WorkshopIndex>,
    hash_hits: HashMap<String, (String, String, usize)>,
    digests: HashMap<PathBuf, ([u8; 20], u64)>,
    /// The Workshop item excluded as the pack under investigation.
    excluded: Option<String>,
}

/// Why a file the local pass examined has no origin.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Unresolved {
    /// No installed manifest publishes this file name.
    Unlisted,
    /// A manifest publishes the name, but no prefix and no hash matched it.
    NoMatch,
    /// The file could not be read or hashed.
    Unreadable(String),
    /// Only an item without a manifest lists the name, so no hash can
    /// confirm it and prefix matching is the only route.
    LegacyOnly,
}

impl Unresolved {
    /// The short heading for the reason, in the order the reasons are
    /// ranked: unlisted, unmatched, unreadable, legacy.
    fn heading(&self) -> &'static str {
        match self {
            Unresolved::Unlisted => "no installed item publishes this file name",
            Unresolved::NoMatch => "the name is published, but no prefix or hash matches",
            Unresolved::Unreadable(_) => "the file could not be read",
            Unresolved::LegacyOnly => "only an item without a manifest lists this name",
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Unresolved::Unlisted => 0,
            Unresolved::NoMatch => 1,
            Unresolved::Unreadable(_) => 2,
            Unresolved::LegacyOnly => 3,
        }
    }

    /// The reason as it reads on one file's line.
    fn text(&self) -> String {
        match self {
            Unresolved::Unreadable(error) => format!("unreadable: {error}"),
            other => other.heading().to_string(),
        }
    }
}

/// The read error that stops a file being examined, when there is one.
fn read_error(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) => return Some(error.to_string()),
    };
    let mut byte = [0u8; 1];
    file.read(&mut byte).err().map(|error| error.to_string())
}

/// Why one file has no origin. The raw manifest index answers the name
/// question and the digest map answers the content question, so no file is
/// read twice.
fn unresolved_reason(
    name: &str,
    path: &Path,
    cached_names: &HashSet<String>,
    manifest_index: Option<&WorkshopIndex>,
    digests: &HashMap<PathBuf, ([u8; 20], u64)>,
) -> Unresolved {
    let digest = digests.get(path);
    if digest.is_none() {
        if let Some(error) = read_error(path) {
            return Unresolved::Unreadable(error);
        }
    }
    let Some(manifest_index) = manifest_index else {
        return Unresolved::Unlisted;
    };
    if manifest_index.candidates_for(path).is_empty() {
        // A manifest that publishes the name is what a hash match needs.
        return if cached_names.contains(name) {
            Unresolved::LegacyOnly
        } else {
            Unresolved::Unlisted
        };
    }
    match digest {
        // The name is published, but these bytes are in no manifest.
        Some(_) => Unresolved::NoMatch,
        None => Unresolved::Unreadable("the file could not be hashed".to_string()),
    }
}

/// Examine every PBO in addons/ and decide what the local caches say about
/// it. `all` includes the files `mods.lock` tracks. `require_cache` makes a
/// missing Workshop cache fatal, which a resolving run needs and a report
/// does not: a report can still print what the store holds.
fn local_pass(all: bool, require_cache: bool) -> Result<LocalPass, UksftaError> {
    let caches = find_all_workshop_caches();
    if caches.is_empty() && require_cache {
        return Err(UksftaError::Input("Workshop cache not found".to_string()));
    }
    let addons_dir = Path::new("addons");
    if !addons_dir.exists() {
        return Err(UksftaError::Input("No addons/ directory".to_string()));
    }

    let mut mod_dirs = build_mod_dirs(&caches);

    // Tracked PBO filenames: from mods.lock if present, else all are untracked
    let tracked: HashSet<String> = if all {
        HashSet::new()
    } else {
        let lock = load_lock(Path::new("mods.lock"))?;
        lock.mods
            .values()
            .flat_map(|m| m.files.iter())
            .filter_map(|f| {
                Path::new(f)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
            })
            .collect()
    };

    let mut results: Vec<(String, PathBuf, Option<ResolvedOrigin>)> = Vec::new();

    for pbo in find_pbos(addons_dir) {
        let Some(name) = pbo.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        if !all && tracked.contains(&name) {
            continue;
        }
        results.push((name, pbo, None));
    }

    // The depot manifest index holds the exact bytes of every installed
    // Workshop file. A name and size find candidates; a hash confirms one.
    let manifest_index = WorkshopIndex::load();

    // The pack publishes its own files, so it is never an origin candidate.
    let names: Vec<String> = results.iter().map(|(name, _, _)| name.clone()).collect();
    let excluded = pack_identity(&caches, Path::new("."), manifest_index.as_ref(), &names);
    // Every PBO name an installed folder holds, taken before the pack is
    // dropped: a name only such a folder lists has no manifest to hash.
    let cached_names: HashSet<String> = mod_dirs
        .iter()
        .flat_map(|dir| dir.pbos.iter())
        .filter_map(|pbo| {
            pbo.path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
        })
        .collect();
    if let Some(id) = excluded.as_deref() {
        println!("Excluding the pack's own item: {id}");
        mod_dirs.retain(|dir| dir.id != id);
    }

    // Build a single-pass index of every cached PBO name to its folders
    let index = build_pbo_index(&mod_dirs);
    let mut hash_hits: HashMap<String, (String, String, usize)> = HashMap::new();

    // First pass: prefix origin and candidate discovery read no file body.
    let mut target_prefixes: HashMap<String, Option<String>> = HashMap::new();
    for (pbo_name, pbo_path, origin) in &mut results {
        let target_prefix = pbo_prefix(pbo_path);
        let candidates = index.candidates(pbo_name);
        *origin = resolve_pbo_from_index(pbo_path, candidates, target_prefix.as_deref());
        target_prefixes.insert(pbo_name.clone(), target_prefix);
    }

    // One bounded batch hashes every file with a name candidate. An
    // unchanged file is read from the hash cache instead.
    let hash_paths: Vec<PathBuf> = results
        .iter()
        .filter(|(_, path, _)| {
            manifest_index
                .as_ref()
                .is_some_and(|index| !index.candidates_for(path).is_empty())
        })
        .map(|(_, path, _)| path.clone())
        .collect();
    let mut hashes = PboHashes::load(&PboHashes::default_path());
    let digests: HashMap<PathBuf, ([u8; 20], u64)> = hash_paths
        .iter()
        .cloned()
        .zip(hashes.digests(&hash_paths))
        .filter_map(|(path, digest)| digest.map(|digest| (path, digest)))
        .collect();

    // A file the pack publishes and nothing else does is pack content, not
    // an unresolved file. Decide from the index before the pack is dropped.
    let mut pack_only: HashMap<String, String> = HashMap::new();
    if let (Some(index), Some(pack_id)) = (manifest_index.as_ref(), excluded.as_deref()) {
        for (pbo_name, pbo_path, origin) in &results {
            if origin.is_some() {
                continue;
            }
            let Some((sha, size)) = digests.get(pbo_path) else {
                continue;
            };
            if pack_publishes_alone(index.lookup(sha, *size), pack_id) {
                pack_only.insert(pbo_name.clone(), pack_id.to_string());
            }
        }
    }

    // Why each file has no origin, decided against the raw index: the ask is
    // whether any installed item publishes the name, and the pack answers
    // that even when it is excluded as an origin.
    let mut reasons: HashMap<String, Unresolved> = HashMap::new();
    for (pbo_name, pbo_path, origin) in &results {
        if origin.is_some() || pack_only.contains_key(pbo_name) {
            continue;
        }
        reasons.insert(
            pbo_name.clone(),
            unresolved_reason(
                pbo_name,
                pbo_path,
                &cached_names,
                manifest_index.as_ref(),
                &digests,
            ),
        );
    }

    let manifest_index = manifest_index.map(|mut index| {
        if let Some(pack_id) = excluded.as_deref() {
            index.exclude_item(pack_id);
        }
        index
    });

    for (pbo_name, pbo_path, origin) in &mut results {
        let Some(index) = manifest_index.as_ref() else {
            break;
        };
        let Some((sha, size)) = digests.get(pbo_path) else {
            continue;
        };
        let entries = index.lookup(sha, *size);
        if entries.is_empty() {
            continue;
        }
        let chosen = index
            .pick(entries, origin.as_ref().map(|o| o.id.as_str()))
            .expect("a confirmed match has at least one entry");
        // The prefix still decides whether the file belongs to an
        // aggregate pack, but only while the hash confirms that same item.
        let confirmed_prefix = origin
            .as_ref()
            .is_some_and(|resolved| resolved.id == chosen.published_id);
        let is_pack = confirmed_prefix && origin.as_ref().is_some_and(|resolved| resolved.is_pack);
        hash_hits.insert(
            pbo_name.clone(),
            (
                chosen.published_id.clone(),
                chosen.path.clone(),
                crate::workshop_manifest::distinct_items(entries),
            ),
        );
        *origin = Some(ResolvedOrigin {
            id: chosen.published_id.clone(),
            prefix: target_prefixes.get(pbo_name).cloned().flatten(),
            is_pack,
        });
    }
    hashes.finish();

    // A file the hash pass placed is resolved, so its provisional reason
    // goes away.
    for (pbo_name, _, origin) in &results {
        if origin.is_some() {
            reasons.remove(pbo_name);
        }
    }

    Ok(LocalPass {
        results,
        pack_only,
        reasons,
        mod_dirs,
        manifest_index,
        hash_hits,
        digests,
        excluded,
    })
}

impl LocalPass {
    /// An installed item with a newer published manifest, when the index
    /// records one for a resolved origin.
    fn print_updates(&self) {
        let Some(index) = self.manifest_index.as_ref() else {
            return;
        };
        let mut ids: Vec<&str> = self
            .results
            .iter()
            .filter_map(|(_, _, origin)| origin.as_ref().map(|origin| origin.id.as_str()))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            if let Some((installed, published)) = index.update_for(id) {
                println!("  update available: {id}: installed {installed}, published {published}");
            }
        }
    }

    /// Print one line per PBO and return how many the local caches could
    /// not place.
    fn print_lines(&self, use_colour: bool) -> usize {
        let mut unknown_count = 0;
        for (pbo, path, origin) in &self.results {
            match self.local_line(pbo, path, origin.as_ref(), use_colour) {
                Some((_, line)) => println!("{line}"),
                None => {
                    unknown_count += 1;
                    let reason = self
                        .reasons
                        .get(pbo)
                        .map(Unresolved::text)
                        .unwrap_or_default();
                    println!(
                        "  {} {} - {}",
                        paint(use_colour, C_RED, "[UNKNOWN]"),
                        sanitize_for_terminal(pbo),
                        reason
                    );
                }
            }
        }
        unknown_count
    }

    /// One short block naming each given file under its reason, so a pack
    /// with many misses stays readable.
    fn print_why(&self, files: &[&str], use_colour: bool) {
        let mut groups: Vec<(u8, &'static str, Vec<&str>)> = Vec::new();
        for pbo in files {
            let Some(reason) = self.reasons.get(*pbo) else {
                continue;
            };
            let rank = reason.rank();
            match groups
                .iter_mut()
                .find(|(group_rank, _, _)| *group_rank == rank)
            {
                Some((_, _, names)) => names.push(pbo),
                None => groups.push((rank, reason.heading(), vec![pbo])),
            }
        }
        if groups.is_empty() {
            return;
        }
        groups.sort_by_key(|(rank, _, _)| *rank);

        let total: usize = groups.iter().map(|(_, _, names)| names.len()).sum();
        println!(
            "\n{} {} file(s) are unresolved:",
            paint(use_colour, C_RED, "Why"),
            total
        );
        for (_, heading, mut names) in groups {
            names.sort_unstable();
            println!("  {heading}:");
            for line in wrap_names(&names, WHY_WIDTH) {
                println!("    {line}");
            }
        }
    }

    /// The local verdict for one examined PBO: a resolved origin, or a file
    /// only the excluded pack publishes. `None` means the local caches
    /// cannot place it.
    fn local_line(
        &self,
        pbo: &str,
        path: &Path,
        origin: Option<&ResolvedOrigin>,
        use_colour: bool,
    ) -> Option<(ReportOrigin, String)> {
        if let Some(origin) = origin {
            return Some((
                ReportOrigin::Local,
                self.line(pbo, path, origin, use_colour),
            ));
        }
        let pack_id = self.pack_only.get(pbo)?;
        Some((ReportOrigin::Pack, pack_line(pbo, pack_id, use_colour)))
    }

    /// The verdict line for one PBO the local pass placed.
    fn line(&self, pbo: &str, path: &Path, origin: &ResolvedOrigin, use_colour: bool) -> String {
        let id = &origin.id;
        let meta = self
            .mod_dirs
            .iter()
            .find(|d| &d.id == id)
            .map(|d| get_mod_metadata(&d.path))
            .unwrap_or_default();
        let name = if meta.name.is_empty() {
            format!("Mod {}", id)
        } else {
            meta.name
        };
        let differs = self
            .manifest_index
            .as_ref()
            .map(|index| {
                version_note(
                    index,
                    origin,
                    pbo,
                    path,
                    self.digests.get(path).map(|(sha, _)| sha),
                )
            })
            .unwrap_or_default();
        if origin.is_pack {
            format!(
                "  {} {} -> {} ({}) {} [pack: prefix {} — verify source]{}",
                paint(use_colour, C_GREEN, "[PACK]"),
                pbo,
                name,
                id,
                workshop_url(id),
                origin.prefix.as_deref().unwrap_or("unknown"),
                differs
            )
        } else {
            let confirmed = self
                .hash_hits
                .get(pbo)
                .map(|(_, path, shared)| {
                    let extra = if *shared > 1 {
                        format!(", shared by {} items", shared)
                    } else {
                        String::new()
                    };
                    format!(" [content hash: {path}{extra}]")
                })
                .unwrap_or_default();
            format!(
                "  {} {} -> {} ({}) {}{}{}",
                paint(use_colour, C_GREEN, "[RESOLVED]"),
                pbo,
                name,
                id,
                workshop_url(id),
                confirmed,
                differs
            )
        }
    }
}

/// The Workshop id of the pack being investigated. Three signals, in order:
/// the current directory is itself a Workshop folder; `meta.cpp` declares a
/// `publishedid`; or one installed item publishes at least half of this
/// pack's PBO names, with at least [`COVERAGE_MIN_NAMES`] of them.
fn pack_identity(
    caches: &[PathBuf],
    root: &Path,
    index: Option<&WorkshopIndex>,
    names: &[String],
) -> Option<String> {
    if let Some(id) = self_workshop_id(caches) {
        return Some(id);
    }
    if let Some(id) = declared_pack_id(root) {
        return Some(id);
    }
    index.and_then(|index| index.items_covering(names))
}

/// The `publishedid` this folder declares in `meta.cpp`, if any.
fn declared_pack_id(root: &Path) -> Option<String> {
    get_mod_metadata(root)
        .publishedid
        .filter(|id| !id.is_empty())
}

/// True when the excluded pack publishes this file and nothing else does.
fn pack_publishes_alone(entries: &[crate::workshop_manifest::IndexEntry], pack_id: &str) -> bool {
    !entries.is_empty() && entries.iter().all(|entry| entry.published_id == pack_id)
}

/// The line for a file only the excluded pack publishes. It is that pack's
/// own content, which is a fact worth printing, not a failed match.
fn pack_line(pbo: &str, pack_id: &str, use_colour: bool) -> String {
    format!(
        "  {} {} - the pack's own file ({})",
        paint(use_colour, C_YELLOW, "[PACK]"),
        sanitize_for_terminal(pbo),
        sanitize_for_terminal(pack_id)
    )
}

/// The width a group of names is wrapped to inside the `Why` block.
const WHY_WIDTH: usize = 72;

/// Fill lines of comma-separated names, so a group of seventy stays
/// readable instead of running off the terminal.
fn wrap_names(names: &[&str], width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for name in names {
        if !current.is_empty() && current.len() + 2 + name.len() > width {
            lines.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push_str(", ");
        }
        current.push_str(name);
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// A note for a file whose bytes are not the copy Steam installed for its
/// item: a different size, or a different hash when one is already known.
/// A file can legitimately differ, because an item may publish one version
/// per game branch.
fn version_note(
    index: &WorkshopIndex,
    origin: &ResolvedOrigin,
    pbo: &str,
    path: &Path,
    digest: Option<&[u8; 20]>,
) -> String {
    let Some(entry) = index.installed_entry(&origin.id, pbo) else {
        return String::new();
    };
    let size = std::fs::metadata(path).map(|metadata| metadata.len()).ok();
    if size.is_some_and(|size| size != entry.size) {
        return " [differs from the installed copy]".to_string();
    }
    match (digest, size) {
        (Some(digest), Some(size))
            if index
                .lookup(digest, size)
                .iter()
                .all(|entry| entry.published_id != origin.id) =>
        {
            " [differs from the installed copy]".to_string()
        }
        _ => String::new(),
    }
}

/// Print the status lines from the store, offline.
///
/// The PBO list decides which files are described; the store decides what
/// is said about each. A PBO the store does not describe, or describes
/// under another fingerprint, prints as unresolved and carries no name.
fn investigate_report() -> Result<(), UksftaError> {
    let local = local_pass(true, false)?;
    if local.results.is_empty() {
        println!("No PBOs in addons/.");
        return Ok(());
    }

    let use_colour = stdout_is_tty();
    let store = load_store(&store_path());
    println!("PBO origin report:");
    println!("  {} PBO(s) examined", local.results.len());
    local.print_updates();

    let mut counts = ReportCounts::default();
    let mut pending: Vec<&str> = Vec::new();
    for (pbo, path, origin) in &local.results {
        let verdict = local.local_line(pbo, path, origin.as_ref(), use_colour);
        // Reading a fingerprint costs a file read, so only a file the local
        // pass cannot place is looked up in the store.
        let stored = if verdict.is_none() {
            stored_line(&store, pbo, path, use_colour)
        } else {
            None
        };
        let reason = local.reasons.get(pbo).map(Unresolved::text);
        let (kind, line) = report_line(pbo, verdict, stored, reason, use_colour);
        if kind == ReportOrigin::Pending {
            pending.push(pbo);
        }
        println!("{line}");
        counts.add(kind);
    }

    if !pending.is_empty() {
        local.print_why(&pending, use_colour);
    }
    println!("\n{}", counts.render(use_colour));
    Ok(())
}

/// Where one report line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportOrigin {
    Local,
    Pack,
    Stored,
    Pending,
}

#[derive(Debug, Default)]
struct ReportCounts {
    local: usize,
    pack: usize,
    stored: usize,
    pending: usize,
}

impl ReportCounts {
    fn add(&mut self, origin: ReportOrigin) {
        match origin {
            ReportOrigin::Local => self.local += 1,
            ReportOrigin::Pack => self.pack += 1,
            ReportOrigin::Stored => self.stored += 1,
            ReportOrigin::Pending => self.pending += 1,
        }
    }

    fn render(&self, use_colour: bool) -> String {
        format!(
            "{}\n  {} resolved from the local Workshop cache\n  {} the pack's own files\n  {} from stored decisions\n  {} not resolved yet",
            paint(use_colour, C_GREEN, "Summary:"),
            self.local,
            self.pack,
            self.stored,
            self.pending
        )
    }
}

/// One report line. The local verdict wins, because it describes the bytes
/// on disk now; a stored decision covers a file the caches lost; and a file
/// with neither needs the online pass, with the local reason when there is
/// one.
fn report_line(
    pbo: &str,
    local: Option<(ReportOrigin, String)>,
    stored: Option<String>,
    reason: Option<String>,
    use_colour: bool,
) -> (ReportOrigin, String) {
    if let Some(verdict) = local {
        return verdict;
    }
    if let Some(line) = stored {
        return (ReportOrigin::Stored, line);
    }
    let reason = reason
        .map(|reason| format!(" ({reason})"))
        .unwrap_or_default();
    (
        ReportOrigin::Pending,
        format!(
            "  {} {} - not resolved yet; run investigate --online{}",
            paint(use_colour, C_RED, "[PENDING]"),
            sanitize_for_terminal(pbo),
            reason
        ),
    )
}

/// The stored decision for one file, when the store holds a confirmed
/// record for exactly these bytes. Any other record is not an identity.
fn stored_line(store: &IdentityStore, pbo: &str, path: &Path, use_colour: bool) -> Option<String> {
    store.pbo.get(pbo)?;
    let fingerprint = pbo_fingerprint(path).unwrap_or_default();
    let item = report_resolutions(store, &[(pbo.to_string(), fingerprint)]).pop()?;
    (item.resolution.status == ResolutionStatus::Confirmed)
        .then(|| format!("  {}", render_resolution(&item, use_colour)))
}

/// The switches one online run needs: whether to drop stored decisions, and
/// the id of the pack being investigated, which is never a candidate.
struct OnlineOptions<'a> {
    refresh: bool,
    self_id: Option<&'a str>,
}

/// Print the online phase: identity resolution and summary.
fn resolve_identities(
    pbos: &[(String, PathBuf)],
    hash_hits: &HashMap<String, (String, String, usize)>,
    addons_dir: &Path,
    mod_dirs: &[ModDir],
    use_colour: bool,
    keyed: Option<&dyn KeyedSearch>,
    options: OnlineOptions<'_>,
) -> Result<(), UksftaError> {
    let OnlineOptions { refresh, self_id } = options;
    let bikey_names = scan_bikey_names(addons_dir);
    if !bikey_names.is_empty() {
        println!("  Signing keys found: {}", bikey_names.join(", "));
    }

    // The origin phase already hashed every PBO that has a name candidate.
    // A hit needs no browse request and no corpus read, so a pack whose
    // files are all installed can finish without either.
    let plan = plan_evidence(pbos, hash_hits, mod_dirs, PboContent::read);
    if !plan.confirmed.is_empty() {
        println!(
            "  {} PBO(s) confirmed by content hash; no request is spent on them.",
            plan.confirmed.len()
        );
    }
    let Some(work) = plan.pending else {
        let rendered = persist(&plan.confirmed, &[], now_secs(), Vec::new());
        println!("\n{}", render_all(&rendered, use_colour));
        println!("\n{}", render_summary(&summary_of(&rendered), use_colour));
        return Ok(());
    };

    println!(
        "\nResolving {} PBO(s) online. The evidence read takes about a minute and \
         Workshop browse requests are paced at one every 4 s, so a run takes minutes.",
        work.pbos.len()
    );

    // Rarity is learned from every installed Workshop PBO, not from this
    // pack alone: a token common across the caches is a family word. A
    // mod directory holds its PBOs in subdirectories, so the corpus is
    // built from the directories that actually hold them.
    let mut corpus_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    corpus_dirs.insert(addons_dir.to_path_buf());
    for pbo in mod_dirs.iter().flat_map(|dir| dir.pbos.iter()) {
        if let Some(parent) = pbo.path.parent() {
            corpus_dirs.insert(parent.to_path_buf());
        }
    }
    let corpus = build_corpus_stats_many(&corpus_dirs.into_iter().collect::<Vec<_>>());

    let store = load_store(&store_path());
    let now = now_secs();
    let (kept, pending) = split_fresh_with(&store, work.evidence, now, refresh);
    if refresh && !store.pbo.is_empty() {
        println!("  --refresh: every stored decision is dropped for this run.");
    }
    if !kept.is_empty() {
        println!(
            "  {} PBO(s) still hold a fresh record; no request is spent on them.",
            kept.len()
        );
    }

    let http = LiveHttp::new();
    let mut limiter = RateLimiter::new(std::thread::sleep);
    let mut ctx = ResolveContext::new(&http, &mut limiter, &corpus, Some(&work.pool));
    if let Some(self_id) = self_id {
        ctx.exclude_item(self_id.to_string());
    }
    if let Some(source) = keyed {
        ctx.use_keyed_search(source);
    }
    ctx.schedule_from(&store);
    // The scan is paced, so a long pack would otherwise print nothing for
    // minutes. One line is rewritten in place until the scan ends.
    let scanning = !pending.is_empty();
    if scanning {
        let started = Instant::now();
        // A captured log keeps one line per step. A terminal rewrites the
        // line in place.
        let terminal = std::io::stdout().is_terminal();
        ctx.set_progress(Box::new(move |progress: &Progress| {
            let line = render_progress(
                progress.done,
                progress.total,
                started.elapsed(),
                &progress.label,
            );
            let mut out = std::io::stdout();
            let _ = if terminal {
                write!(out, "\r{line}\x1b[K")
            } else {
                writeln!(out, "{line}")
            };
            let _ = out.flush();
        }));
    }
    let resolutions = resolve_all(pending, &mut ctx);
    if scanning {
        println!();
    }
    // A refused key invalidates every keyed request, so the run stops
    // before its partial result is written or shown as final.
    let keyed_failure = ctx.keyed_failure().cloned();
    let keyed_report = ctx.keyed_report();
    let items = ctx.seen_items();
    drop(ctx);

    if let Some(error) = keyed_failure {
        return Err(UksftaError::Input(error.message()));
    }

    let mut all = plan.confirmed;
    all.extend(resolutions);
    let rendered = persist(&all, &items, now, kept);

    println!("\n{}", render_all(&rendered, use_colour));
    println!("\n{}", render_summary(&summary_of(&rendered), use_colour));
    if !keyed_report.is_empty() {
        print_keyed_report(&keyed_report, &rendered);
    }
    Ok(())
}

/// A decision from the depot manifest index: the PBO's bytes are exactly a
/// file of the item, so no search is needed.
fn hash_resolution(
    pbo: &(String, PathBuf),
    id: &str,
    path: &str,
    shared: usize,
    mod_dirs: &[ModDir],
) -> PboResolution {
    let fingerprint = pbo_fingerprint(&pbo.1).unwrap_or_default();
    let title = mod_dirs
        .iter()
        .find(|dir| dir.id == id)
        .map(|dir| get_mod_metadata(&dir.path).name)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("Mod {id}"));
    let mut matched_by = vec!["manifest_hash".to_string(), format!("path:{path}")];
    if shared > 1 {
        matched_by.push(format!("shared:{shared}"));
    }

    PboResolution {
        pbo: pbo.0.clone(),
        fingerprint: fingerprint.clone(),
        evidence: IdentityEvidence {
            pbo: pbo.0.clone(),
            fingerprint,
            ..Default::default()
        },
        attempts: Vec::new(),
        resolution: Resolution {
            status: ResolutionStatus::Confirmed,
            id: Some(id.to_string()),
            title: Some(title),
            m: 1.0,
            q: 0.0,
            c: 0.0,
            margin: 0.0,
            query: None,
            matched_by,
        },
        candidates: Vec::new(),
    }
}

/// The examined PBOs after the content-hash partition, with the evidence
/// pass for the ones that still need a query.
struct EvidencePlan {
    /// A decision the depot manifest already settled.
    confirmed: Vec<PboResolution>,
    /// `None` when every examined PBO is confirmed. The pool is then not
    /// built, no PBO content is read, and no request is spent.
    pending: Option<PendingEvidence>,
}

/// The PBOs that still need a query, with the evidence read for them.
struct PendingEvidence {
    pbos: Vec<(String, PathBuf)>,
    pool: EvidencePool,
    evidence: Vec<IdentityEvidence>,
}

/// Split the examined PBOs by content-hash confirmation, then read one
/// record per PBO that still needs a query.
///
/// `read` is the only PBO content read on this path. A confirmed PBO is
/// never read: the origin phase hashed its bytes and the manifest names
/// its item. The pool covers the pending PBOs alone, so a mixed pack
/// spends no read on the files the hash already proved, and a run with
/// nothing pending builds no pool at all.
fn plan_evidence(
    pbos: &[(String, PathBuf)],
    hash_hits: &HashMap<String, (String, String, usize)>,
    mod_dirs: &[ModDir],
    mut read: impl FnMut(&Path) -> PboContent,
) -> EvidencePlan {
    let mut confirmed = Vec::new();
    let mut waiting: Vec<(String, PathBuf)> = Vec::new();
    for pbo in pbos {
        match hash_hits.get(&pbo.0) {
            Some((id, path, shared)) => {
                confirmed.push(hash_resolution(pbo, id, path, *shared, mod_dirs));
            }
            None => waiting.push(pbo.clone()),
        }
    }
    if waiting.is_empty() {
        return EvidencePlan {
            confirmed,
            pending: None,
        };
    }
    // Sorted by path, as the whole-pack pool was, so a partial pool keeps
    // the pack's file order.
    waiting.sort();

    // One read per pending PBO serves both the pool and the identity
    // extractor. The read is released before the next PBO, so a large
    // pack is never held in memory at once.
    let mut builder = PoolBuilder::new();
    let mut evidence = Vec::with_capacity(waiting.len());
    for (_, path) in &waiting {
        let content = read(path);
        builder.add(&content);
        evidence.push(extract_identity_from(&content));
    }
    EvidencePlan {
        confirmed,
        pending: Some(PendingEvidence {
            pbos: waiting,
            pool: builder.finish(),
            evidence,
        }),
    }
}

/// The keyed search per PBO: queries sent, ranked candidates, and the
/// identity the evidence rules confirmed. The top hit is never promoted.
fn print_keyed_report(reports: &[KeyedReport], resolutions: &[PboResolution]) {
    println!("\nSteam search candidates (search only; nothing is downloaded):");
    for report in reports {
        println!("  {}", sanitize_for_terminal(&report.pbo));
        let queries = report
            .queries
            .iter()
            .map(|text| format!("\"{}\"", sanitize_for_terminal(text)))
            .collect::<Vec<_>>()
            .join(", ");
        println!("    queries: {queries}");
        if report.ranked.is_empty() {
            println!("    no candidates");
        }
        for (position, (id, title)) in report.ranked.iter().take(KEYED_REPORT_TOP).enumerate() {
            println!(
                "    {}. {} ({})",
                position + 1,
                sanitize_for_terminal(title),
                sanitize_for_terminal(id)
            );
        }
        let confirmed = resolutions.iter().find(|item| {
            item.pbo == report.pbo && item.resolution.status == ResolutionStatus::Confirmed
        });
        match confirmed {
            Some(item) => {
                let title =
                    sanitize_for_terminal(item.resolution.title.as_deref().unwrap_or_default());
                let id = sanitize_for_terminal(item.resolution.id.as_deref().unwrap_or_default());
                println!("    confirmed: \"{title}\" ({id})");
            }
            None => println!("    no identity confirmed by the evidence rules"),
        }
    }
}

/// Ranked keyed candidates shown per PBO.
const KEYED_REPORT_TOP: usize = 5;

/// Merge this run into the store, save it, and return the records the
/// store now holds for exactly these PBOs.
///
/// A record reused from the store is rendered from the store rather than
/// merged again, so its attempt time still dates the query that produced
/// it and an unresolved record keeps its seven-day clock.
fn persist(
    resolutions: &[PboResolution],
    items: &[SeenItem],
    now: u64,
    kept: Vec<PboResolution>,
) -> Vec<PboResolution> {
    let path = store_path();
    let mut store: IdentityStore = load_store(&path);
    let mut rendered = record_run(&mut store, resolutions, items, now);
    rendered.extend(kept);
    rendered.sort_by(|left, right| left.pbo.cmp(&right.pbo));
    if let Err(error) = save_store(&path, &store) {
        eprintln!("Warning: could not save {}: {error}", path.display());
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn pbo(name: &str) -> (String, PathBuf) {
        (name.to_string(), Path::new("addons").join(name))
    }

    fn hits(entries: &[(&str, &str)]) -> HashMap<String, (String, String, usize)> {
        entries
            .iter()
            .map(|(name, id)| {
                (
                    name.to_string(),
                    (id.to_string(), format!("Addons\\{name}"), 1),
                )
            })
            .collect()
    }

    /// A content record with no bytes: enough for the pool and the
    /// clauses that need no packed config.
    fn fake_content(path: &Path) -> PboContent {
        PboContent {
            path: path.to_path_buf(),
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            head: Vec::new(),
            sources: Vec::new(),
            truncated: false,
        }
    }

    #[test]
    fn all_confirmed_plan_builds_no_pool_and_reads_no_pbo() {
        let examined = [pbo("a.pbo"), pbo("b.pbo")];
        let hits = hits(&[("a.pbo", "1"), ("b.pbo", "2")]);
        let reads = Cell::new(0usize);

        let plan = plan_evidence(&examined, &hits, &[], |path| {
            reads.set(reads.get() + 1);
            fake_content(path)
        });

        assert_eq!(reads.get(), 0);
        assert!(plan.pending.is_none());
        assert_eq!(plan.confirmed.len(), 2);
        assert!(plan
            .confirmed
            .iter()
            .all(|item| item.resolution.status == ResolutionStatus::Confirmed));
    }

    #[test]
    fn mixed_plan_builds_the_pool_for_the_unconfirmed_pbo_only() {
        let examined = [pbo("a.pbo"), pbo("miss.pbo"), pbo("b.pbo")];
        let hits = hits(&[("a.pbo", "1"), ("b.pbo", "2")]);
        let reads = Cell::new(0usize);

        let plan = plan_evidence(&examined, &hits, &[], |path| {
            reads.set(reads.get() + 1);
            fake_content(path)
        });

        let pending = plan.pending.expect("a miss keeps the pool");
        assert_eq!(reads.get(), 1);
        assert_eq!(pending.pbos.len(), 1);
        assert_eq!(pending.pbos[0].0, "miss.pbo");
        assert_eq!(pending.evidence.len(), 1);
        assert_eq!(pending.evidence[0].pbo, "miss.pbo");
        assert_eq!(pending.pool.corpus.docs, 1);
    }

    #[test]
    fn settled_lines_render_as_the_store_reports_them() {
        let dir = std::env::temp_dir().join("uksfta-online-settled-lines");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ade_core.pbo");
        std::fs::write(&path, b"hash-confirmed content").unwrap();

        let examined = vec![("ade_core.pbo".to_string(), path.clone())];
        let hits = hits(&[("ade_core.pbo", "123")]);
        let plan = plan_evidence(&examined, &hits, &[], fake_content);
        assert!(plan.pending.is_none());

        let mut store = IdentityStore::empty();
        record_run(&mut store, &plan.confirmed, &[], 1_000);
        let fingerprint = plan.confirmed[0].fingerprint.clone();
        let reported = report_resolutions(&store, &[("ade_core.pbo".to_string(), fingerprint)]);

        assert_eq!(
            render_all(&plan.confirmed, false),
            render_all(&reported, false)
        );
        assert_eq!(
            render_summary(&summary_of(&plan.confirmed), false),
            render_summary(&summary_of(&reported), false)
        );
    }

    const PACK: &str = "3662499431";

    fn entry(id: &str, name: &str) -> crate::workshop_manifest::IndexEntry {
        crate::workshop_manifest::IndexEntry {
            published_id: id.to_string(),
            path: format!("Addons\\{name}"),
            size: 100,
        }
    }

    #[test]
    fn a_file_only_the_pack_publishes_is_pack_content() {
        assert!(pack_publishes_alone(&[entry(PACK, "pack_only.pbo")], PACK));
        assert!(!pack_publishes_alone(
            &[entry(PACK, "shared.pbo"), entry("3336740643", "shared.pbo")],
            PACK
        ));
        assert!(!pack_publishes_alone(&[], PACK));
    }

    fn pass_with_pack_only(entries: &[(&str, &str)]) -> LocalPass {
        LocalPass {
            results: Vec::new(),
            pack_only: entries
                .iter()
                .map(|(pbo, id)| (pbo.to_string(), id.to_string()))
                .collect(),
            reasons: HashMap::new(),
            mod_dirs: Vec::new(),
            manifest_index: None,
            hash_hits: HashMap::new(),
            digests: HashMap::new(),
            excluded: Some(PACK.to_string()),
        }
    }

    #[test]
    fn a_pack_only_file_prints_as_pack_content_in_both_outputs() {
        // `investigate` and `--report` both call `local_line`, so one test
        // covers the pack line in each.
        let pass = pass_with_pack_only(&[("121_SOAR_Gear.pbo", "3549882948")]);
        let path = Path::new("addons").join("121_SOAR_Gear.pbo");

        let (kind, line) = pass
            .local_line("121_SOAR_Gear.pbo", &path, None, false)
            .expect("the pack publishes this file");
        assert_eq!(kind, ReportOrigin::Pack);
        assert!(line.contains("the pack's own file (3549882948)"));
        assert!(!line.contains("[UNKNOWN]"));

        assert!(pass.local_line("other.pbo", &path, None, false).is_none());
    }

    #[test]
    fn the_report_prefers_the_local_verdict_to_a_stored_one() {
        let local = "  [RESOLVED] a.pbo -> [Bro] Milsim Structures (3336740643)";
        let (kind, line) = report_line(
            "a.pbo",
            Some((ReportOrigin::Local, local.to_string())),
            Some("  [confirmed] a.pbo -> \"Old\" (1)".to_string()),
            None,
            false,
        );

        assert_eq!(kind, ReportOrigin::Local);
        assert_eq!(line, local);
    }

    #[test]
    fn the_report_names_pack_content_instead_of_leaving_it_unknown() {
        let (kind, line) = report_line(
            "Bro_ModularWarehouse_Remaster.pbo",
            Some((
                ReportOrigin::Pack,
                pack_line("Bro_ModularWarehouse_Remaster.pbo", PACK, false),
            )),
            None,
            None,
            false,
        );

        assert_eq!(kind, ReportOrigin::Pack);
        assert_eq!(
            line,
            "  [PACK] Bro_ModularWarehouse_Remaster.pbo - the pack's own file (3662499431)"
        );
    }

    #[test]
    fn the_report_falls_back_to_the_stored_decision() {
        let stored = "  [confirmed] a.pbo -> \"\" (3336740643) [content hash: x]";
        let (kind, line) = report_line("a.pbo", None, Some(stored.to_string()), None, false);

        assert_eq!(kind, ReportOrigin::Stored);
        assert_eq!(line, stored);
    }

    #[test]
    fn the_report_asks_for_an_online_run_when_nothing_is_known() {
        let (kind, line) = report_line(
            "a.pbo",
            None,
            None,
            Some("no installed item publishes this file name".to_string()),
            false,
        );

        assert_eq!(kind, ReportOrigin::Pending);
        assert!(line.contains("not resolved yet; run investigate --online"));
        assert!(line.contains("(no installed item publishes this file name)"));
    }

    #[test]
    fn a_confirmed_record_describes_a_file_the_caches_lost() {
        let dir = std::env::temp_dir().join("uksfta-report-stored-line");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lost.pbo");
        std::fs::write(&path, b"lost content").unwrap();
        let pbo = ("lost.pbo".to_string(), path.clone());

        let mut store = IdentityStore::empty();
        record_run(
            &mut store,
            &[hash_resolution(&pbo, "42", "Addons\\lost.pbo", 1, &[])],
            &[],
            1_000,
        );
        assert!(stored_line(&store, "lost.pbo", &path, false).is_some());

        // Other bytes are another file, and no record describes them.
        std::fs::write(&path, b"changed content").unwrap();
        assert!(stored_line(&store, "lost.pbo", &path, false).is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_declared_publishedid_names_the_pack() {
        let dir = std::env::temp_dir().join("uksfta-report-pack-id");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("meta.cpp"), "publishedid = \"3462905403\";\n").unwrap();

        assert_eq!(declared_pack_id(&dir).as_deref(), Some("3462905403"));
        assert_eq!(
            pack_identity(&[], &dir, None, &[]).as_deref(),
            Some("3462905403")
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    fn manifest(name: &str, size: u64, byte: u8) -> crate::workshop_manifest::ManifestFile {
        crate::workshop_manifest::ManifestFile {
            path: format!("Addons\\{name}"),
            size,
            flags: 0,
            sha_content: [byte; 20],
        }
    }

    fn digest_of(path: &Path) -> HashMap<PathBuf, ([u8; 20], u64)> {
        HashMap::from([(
            path.to_path_buf(),
            crate::workshop_manifest::sha1_and_size(path).expect("hash the fixture file"),
        )])
    }

    #[test]
    fn a_name_no_manifest_lists_says_the_source_mod_is_not_installed() {
        let dir = std::env::temp_dir().join("uksfta-reason-unlisted");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("renamed.pbo");
        std::fs::write(&path, b"a copy under a new name").unwrap();

        let index = crate::workshop_manifest::from_mappings(vec![(
            "111".to_string(),
            vec![manifest("original.pbo", 23, 0x01)],
        )]);
        let cached = HashSet::new();

        let reason =
            unresolved_reason("renamed.pbo", &path, &cached, Some(&index), &HashMap::new());
        assert_eq!(reason, Unresolved::Unlisted);
        assert_eq!(reason.text(), "no installed item publishes this file name");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_changed_file_whose_name_is_published_says_no_prefix_or_hash_matches() {
        let dir = std::env::temp_dir().join("uksfta-reason-nomatch");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("grew.pbo");
        let mut content = b"the installed bytes".to_vec();
        let installed = content.len() as u64;
        content.push(0);
        std::fs::write(&path, &content).unwrap();

        let index = crate::workshop_manifest::from_mappings(vec![(
            "111".to_string(),
            vec![manifest("grew.pbo", installed, 0x02)],
        )]);
        let cached = HashSet::new();

        let reason = unresolved_reason("grew.pbo", &path, &cached, Some(&index), &digest_of(&path));
        assert_eq!(reason, Unresolved::NoMatch);
        assert_eq!(
            reason.text(),
            "the name is published, but no prefix or hash matches"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_name_only_a_manifestless_item_lists_says_there_is_no_hash() {
        let dir = std::env::temp_dir().join("uksfta-reason-legacy");
        let folder = dir.join("3549882948").join("addons");
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("legacy.pbo");
        std::fs::write(&path, b"no prefix in this header").unwrap();

        // The item has no manifest, so nothing but the cache folder lists
        // this name.
        let index = crate::workshop_manifest::from_mappings(vec![(
            "111".to_string(),
            vec![manifest("other.pbo", 5, 0x03)],
        )]);
        let cached = HashSet::from(["legacy.pbo".to_string()]);

        let reason = unresolved_reason("legacy.pbo", &path, &cached, Some(&index), &HashMap::new());
        assert_eq!(reason, Unresolved::LegacyOnly);
        assert_eq!(
            reason.text(),
            "only an item without a manifest lists this name"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unreadable_file_says_so_with_the_error() {
        let path = std::env::temp_dir()
            .join("uksfta-reason-missing")
            .join("gone.pbo");
        let cached = HashSet::new();

        let reason = unresolved_reason("gone.pbo", &path, &cached, None, &HashMap::new());
        match &reason {
            Unresolved::Unreadable(error) => assert!(!error.is_empty()),
            other => panic!("expected an unreadable reason, got {other:?}"),
        }
        assert!(reason.text().starts_with("unreadable: "));
    }

    #[test]
    fn a_long_reason_group_wraps_instead_of_running_off_the_line() {
        let names: Vec<String> = (0..40).map(|number| format!("file_{number}.pbo")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();

        let lines = wrap_names(&refs, 40);

        assert!(lines.len() > 1);
        assert!(lines.iter().all(|line| line.len() <= 40));
        assert!(lines.concat().contains("file_0.pbo"));
        assert!(lines.concat().contains("file_39.pbo"));
    }

    #[test]
    fn the_pack_is_found_by_the_files_it_publishes() {
        let mut pack_files: Vec<_> = (0..12)
            .map(|number| manifest(&format!("pack_{number}.pbo"), 100, number as u8))
            .collect();
        pack_files.push(manifest("ace_common.pbo", 100, 0x40));
        let index = crate::workshop_manifest::from_mappings(vec![
            (PACK.to_string(), pack_files),
            (
                "3336740643".to_string(),
                vec![manifest("ace_common.pbo", 100, 0x40)],
            ),
        ]);

        let names: Vec<String> = (0..12)
            .map(|number| format!("pack_{number}.pbo"))
            .chain(["ace_common.pbo".to_string()])
            .collect();

        assert_eq!(
            pack_identity(&[], Path::new("no-pack-here"), Some(&index), &names).as_deref(),
            Some(PACK)
        );
    }
}
