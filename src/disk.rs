use anyhow::Result;
use std::path::Path;
use std::time::{Duration, SystemTime};

// 2026-08-23: raised 10_000 → 100_000 when the media cache moved OFF the
// encrypted root (shared-fate with Postgres/FalkorDB/Docker/router/journald)
// onto the dedicated /mnt/hdd backup drive (233 GB free). The cap stays
// load-bearing there — /mnt/hdd also holds restic (383 GB) + backups — but a
// 100 GB ceiling on a 233-GB-free dedicated drive is a convenience buffer for
// resume/rewatch, not a shared-fate risk to live services. Enforced on EVERY
// torrent-start path (do_play AND Open-in-VLC) via start_torrent_for_play +
// a background periodic sweep, so it can't silently stop being enforced again.
pub const MAX_MEDIA_MB: u64 = 100_000;

/// Match a filesystem entry name against an active-play title, tolerant to
/// separator variation (dots vs spaces vs underscores vs dashes). Used by
/// `prune_disk` / `prune_to_fit` to protect the currently-playing content
/// from eviction even when the torrent release name separates tokens with
/// dots (`The.Boys.S05E03.FLUX.mkv`) while the request title comes in as
/// dashed or spaced (`The Boys S05E03`). Empty `active_title` returns false
/// so callers can use it as the "protect nothing" sentinel.
fn title_matches_active(name: &str, active_title: &str) -> bool {
    if active_title.is_empty() {
        return false;
    }
    let tokenize = |s: &str| -> Vec<String> {
        s.to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect::<String>()
            .split_whitespace()
            .map(|w| w.to_string())
            .collect()
    };
    let name_tokens = tokenize(name);
    let active_tokens = tokenize(active_title);
    if active_tokens.is_empty() {
        return false;
    }
    active_tokens.iter().all(|t| name_tokens.contains(t))
}

/// Minimum free space (MB) on the host filesystem below which spela refuses
/// to start new downloads, regardless of whether its own `~/media/` cap is
/// satisfied. This is a second, independent safety floor that protects
/// the server's system-critical services — kamal-proxy, Docker builds, FalkorDB,
/// Graphiti, AdGuard, journald, etc. — from being starved by a runaway
/// torrent on a machine where spela is a low-priority tenant.
const MIN_FS_FREE_MB: u64 = 20 * 1024;

/// Check if new downloads are safe: media dir must be under its own cap,
/// AND the host filesystem must have enough free space that spela can't
/// put pressure on higher-priority services.
pub fn check_space(media_dir: &Path) -> Result<Option<String>> {
    if !media_dir.exists() {
        return Ok(None);
    }
    let size_bytes = dir_size(media_dir)?;
    let size_mb = size_bytes / (1024 * 1024);
    if size_mb > MAX_MEDIA_MB {
        return Ok(Some(format!(
            "media cache is {}MB (>{}MB cap). Clean up first.",
            size_mb, MAX_MEDIA_MB
        )));
    }

    // Host-filesystem safety floor. `df` is present on every Unix spela
    // runs on (Ubuntu, macOS); if it's missing or its output is unparseable
    // we treat the check as unenforceable rather than refusing the play,
    // otherwise spela becomes unusable on the slightest parser regression.
    if let Some(free_mb) = fs_free_mb(media_dir) {
        if free_mb < MIN_FS_FREE_MB {
            return Ok(Some(format!(
                "Host filesystem has only {}MB free (<{}MB safety floor); spela is backing off to keep the server's critical services unaffected.",
                free_mb, MIN_FS_FREE_MB
            )));
        }
    }

    Ok(None)
}

/// Query the host filesystem free space (MB) via `df -Pk <path>`. Returns
/// `None` on any failure (missing binary, non-zero exit, parse error, etc.)
/// so callers can treat the safety floor as best-effort.
fn fs_free_mb(path: &Path) -> Option<u64> {
    crate::outside::pretended_free_mb().or_else(|| crate::platform::free_mb(path))
}

/// When anything in `path` was last written. A folder's own time only moves
/// when a name in it is added or removed, so a download still arriving, or one
/// that finished hours after it began, looked a day older than it was.
fn last_written(path: &Path) -> Option<SystemTime> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let own = meta.modified().ok()?;
    if !meta.is_dir() {
        return Some(own);
    }
    std::fs::read_dir(path)
        .ok()?
        .flatten()
        .filter_map(|entry| last_written(&entry.path()))
        .try_fold(own, |newest, t| Some(newest.max(t)))
}

/// Length and bytes on disk of the biggest file in `path`.
fn biggest_file(path: &Path) -> (u64, u64) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return (0, 0);
    };
    if meta.is_file() {
        return (meta.len(), crate::platform::allocated_bytes(path, &meta));
    }
    if !meta.is_dir() {
        return (0, 0);
    }
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| biggest_file(&entry.path()))
        .max_by_key(|(len, _)| *len)
        .unwrap_or((0, 0))
}

/// Is the film in this folder all there? `.spela_done` is only written for a
/// cast, so a finished download played any other way has to be measured.
fn holds_a_whole_film(path: &Path) -> bool {
    let (len, on_disk) = biggest_file(path);
    len > 0 && on_disk >= len
}

/// Smart Disk Hygiene: age-based prune of media_dir entries, as a PLAN.
///
/// 2026-11-22: this used to delete as it walked. Deleting a file librqbit still holds
/// open frees nothing until the next restart (the 30 GB film that stayed allocated), so
/// the age and cap pruners now only CHOOSE what goes; the server stops each victim's
/// torrent first and then deletes (`server::prune_media`). Pure: it deletes nothing.
///
/// - Active title: NEVER touched (contains match). If `active_title` is empty,
///   NOTHING is protected via title match — use an explicit non-empty sentinel
///   if you need to protect something. Empty active_title used to be a silent
///   no-op because `"anything".contains("")` matches, so `prune_disk` skipped
///   every entry. Apr 15, 2026 fix: the empty-string contains check is
///   short-circuited so an empty active_title means "protect nothing".
/// - Top-level files: handled same as directories (Apr 15, 2026 fix — earlier
///   versions only walked directories, so single-file torrents at the media
///   root like `Movie.2026.1080p.FLUX.mkv` were immortal).
/// - Completed (directory containing `.spela_done`): deleted after 7 days.
/// - Top-level single-file releases: treated as completed once present (no
///   `.spela_done` marker exists for files), so the 7-day grace applies.
/// - Partial / in-progress directories: deleted after 24h of inactivity.
pub fn plan_age_prune(media_dir: &Path, active_title: &str) -> Vec<Eviction> {
    let mut plan = Vec::new();
    if !media_dir.exists() {
        return plan;
    }
    let now = SystemTime::now();

    let entries = match std::fs::read_dir(media_dir) {
        Ok(e) => e,
        Err(_) => return plan,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();

        // Protect the active title — token-based match so dot-separated
        // torrent filenames (`The.Boys.S05E03.FLUX.mkv`) line up with
        // space-separated request titles (`The Boys S05E03`). Empty
        // active_title protects nothing (was a silent no-op before Apr 15).
        if title_matches_active(&name, active_title) {
            continue;
        }

        // Apr 30, 2026 (M9): refuse to delete symlinks. media_dir is
        // canonicalized at do_play but symlinks WITHIN can still escape
        // (a symlink at ~/media/foo -> ~/Documents would let prune nuke
        // user data). Skip symlinks entirely; remove_dir_all only acts on
        // physical entries owned by the torrent client.
        if let Ok(ft) = entry.file_type() {
            if ft.is_symlink() {
                tracing::debug!("prune_disk: skipping symlink {:?}", path);
                continue;
            }
        }
        let Some(modified) = last_written(&path) else {
            continue;
        };
        let age = match now.duration_since(modified) {
            Ok(a) => a,
            Err(_) => continue,
        };

        let is_dir = path.is_dir();
        let is_completed_dir =
            is_dir && (path.join(".spela_done").exists() || holds_a_whole_film(&path));
        // Top-level files are treated as completed (no per-file done marker
        // is ever written — the torrent's output on a single-file release
        // IS the bypass cache), so they get the same 7-day grace as
        // completed season-pack folders.
        let is_completed_file = !is_dir;
        let max_age = if is_completed_dir || is_completed_file {
            Duration::from_secs(7 * 24 * 3600)
        } else {
            Duration::from_secs(24 * 3600)
        };

        if age > max_age {
            tracing::info!(
                "Smart Disk Hygiene: pruning '{}' (age {}h, {}, age-based)",
                name,
                age.as_secs() / 3600,
                if is_dir {
                    if is_completed_dir {
                        "completed-dir"
                    } else {
                        "partial-dir"
                    }
                } else {
                    "file"
                }
            );
            let bytes = dir_size(&path).unwrap_or(0);
            plan.push(Eviction { path, bytes });
        }
    }
    plan
}

/// Delete one planned entry from disk. The caller has already released any torrent
/// that holds it open (`server::prune_media`).
pub fn delete_entry(path: &Path) {
    if path.is_dir() {
        let _ = std::fs::remove_dir_all(path);
    } else if path.exists() {
        let _ = std::fs::remove_file(path);
    }
}

/// Self-healing cap enforcement, as a PLAN: the age-based plan first, then, if
/// `media_dir` would still be over `target_mb`, the oldest entries (LRU by mtime) until
/// it is under, always skipping the currently-active title. Pure: it deletes nothing.
///
/// This turns `MAX_MEDIA_MB` from a REFUSAL wall into a SELF-MAINTAINING
/// upper bound: instead of `spela play` failing with "~/media/ is 13GB > 10GB
/// cap" when the user has been watching lots of content, spela silently
/// evicts the oldest cached torrent to make room.
///
/// Apr 15, 2026: added after a debug session where 8-day-old `28 Years Later`
/// files + multiple 4GB The Boys episodes filled the cache to 13GB and every
/// new play bounced off the 10GB cap. The old prune_disk couldn't help
/// because (a) top-level files were ignored and (b) the recent episodes
/// were under the 24h/7d age thresholds. LRU pressure eviction breaks both
/// of those stalemates.
pub fn plan_cap_prune(media_dir: &Path, active_title: &str, target_mb: u64) -> Vec<Eviction> {
    if !media_dir.exists() {
        return Vec::new();
    }
    // Phase 1: age-based cleanup (fast, removes obviously stale entries).
    let mut plan = plan_age_prune(media_dir, active_title);

    // Phase 2: if still over target after phase 1, LRU-evict.
    //
    // Apr 30, 2026 (M2 perf): collects+sorts once and walks the sorted list. The
    // 2026-11-22 plan form cannot re-measure the directory after each deletion (nothing
    // is deleted yet), so it subtracts each planned entry's allocated bytes instead.
    let initial_mb = match dir_size(media_dir) {
        Ok(bytes) => bytes / (1024 * 1024),
        Err(_) => return plan,
    };
    let mut remaining_mb =
        initial_mb.saturating_sub(plan.iter().map(|e| e.bytes).sum::<u64>() / (1024 * 1024));
    if remaining_mb <= target_mb {
        return plan;
    }

    let entries_iter = match std::fs::read_dir(media_dir) {
        Ok(e) => e,
        Err(_) => return plan,
    };
    let already: std::collections::HashSet<std::path::PathBuf> =
        plan.iter().map(|e| e.path.clone()).collect();
    let mut candidates: Vec<(SystemTime, std::path::PathBuf)> = entries_iter
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if title_matches_active(&name, active_title) || already.contains(&path) {
                return None;
            }
            // M9 (Apr 30): refuse to evict symlinks — same defense as
            // the age plan, prevents escape from media_dir.
            if let Ok(ft) = entry.file_type() {
                if ft.is_symlink() {
                    return None;
                }
            }
            // Preserve tiny subtitle / helper files — they aren't meaningful
            // cache pressure and their mtime can be misleading.
            if !path.is_dir() {
                if let Ok(meta) = entry.metadata() {
                    if meta.len() < 5 * 1024 * 1024 {
                        return None;
                    }
                }
            }
            let modified = last_written(&path)?;
            Some((modified, path))
        })
        .collect();

    if candidates.is_empty() {
        tracing::warn!(
            "prune_to_fit: media_dir {}MB > target {}MB but no prunable entries left",
            remaining_mb,
            target_mb
        );
        return plan;
    }
    candidates.sort_by_key(|(t, _)| *t);

    // Evict oldest-first until under cap or candidates exhausted.
    for (mtime, path) in candidates {
        if remaining_mb <= target_mb {
            return plan;
        }
        let age_h = SystemTime::now()
            .duration_since(mtime)
            .ok()
            .map(|d| d.as_secs() / 3600)
            .unwrap_or(0);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        tracing::info!(
            "prune_to_fit: LRU-evicting '{}' (age {}h) to bring media_dir under {}MB cap",
            name,
            age_h,
            target_mb
        );
        let bytes = dir_size(&path).unwrap_or(0);
        remaining_mb = remaining_mb.saturating_sub(bytes / (1024 * 1024));
        plan.push(Eviction { path, bytes });
    }

    if remaining_mb > target_mb {
        tracing::warn!(
            "prune_to_fit: exhausted candidates with media_dir at {}MB > target {}MB",
            remaining_mb,
            target_mb
        );
    }
    plan
}

/// Test-only executors: delete what the plan chose, with no torrent to release. The
/// production path is `server::prune_media`, which stops each victim's torrent first;
/// these are not compiled into it, so nothing can delete without that step again.
#[cfg(test)]
fn prune_disk(media_dir: &Path, active_title: &str) {
    for ev in plan_age_prune(media_dir, active_title) {
        delete_entry(&ev.path);
    }
}

#[cfg(test)]
fn prune_to_fit(media_dir: &Path, active_title: &str, target_mb: u64) {
    for ev in plan_cap_prune(media_dir, active_title, target_mb) {
        delete_entry(&ev.path);
    }
}

/// Room, in MB, to make for ONE new play when its size is not known yet. A good
/// 1080p episode is 1-3 GB, a lean 4K film 20-25 GB, and the ranker's "lean before
/// fat" rule keeps picks under about 30 GB, so this is the largest ordinary pick.
pub const DEFAULT_INCOMING_MB: u64 = 30 * 1024;

/// An entry chosen to be deleted so that a new play fits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Eviction {
    pub path: std::path::PathBuf,
    /// Allocated bytes (sparse-aware) that deleting it frees.
    pub bytes: u64,
}

/// How many MB must be freed so that the host filesystem keeps its safety floor AND
/// has room for `incoming_mb`. Zero when there is already room.
pub fn shortfall_mb(free_mb: u64, incoming_mb: u64) -> u64 {
    (MIN_FS_FREE_MB + incoming_mb).saturating_sub(free_mb)
}

/// MB to free on this host for a play of `incoming_mb`, or `None` when the free
/// space cannot be read (the floor is best-effort there, as in `check_space`).
pub fn host_shortfall_mb(media_dir: &Path, incoming_mb: u64) -> Option<u64> {
    fs_free_mb(media_dir).map(|free| shortfall_mb(free, incoming_mb))
}

/// 2026-11-22: choose what to delete so that a new play fits. The host-filesystem
/// floor used to REFUSE the play ("17468MB free, <20480MB safety floor") while 55 GB
/// of films nobody was watching sat in the cache, because only the 100 GB cap ever
/// evicted. The cache shares its disk with the backup repositories, which grow, so
/// the cap alone cannot keep the floor.
///
/// Ranking is age x size, largest first: an old large file frees the most room for the
/// fewest deletions, and a fresh one or a small one goes last. Entries are added in
/// rank order until their allocated bytes cover `need_bytes`, then it stops.
///
/// Never planned: the active title; anything modified within `min_age` (a download in
/// flight, or one finished and not yet watched); symlinks (never followed out of the
/// directory); loose files under 5 MB (subtitles, helpers). Pure: it deletes nothing.
pub fn plan_free_space_eviction(
    media_dir: &Path,
    active_title: &str,
    need_bytes: u64,
    min_age: Duration,
) -> Vec<Eviction> {
    if need_bytes == 0 || !media_dir.exists() {
        return Vec::new();
    }
    let now = SystemTime::now();
    let entries = match std::fs::read_dir(media_dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut ranked: Vec<(u128, Eviction)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if title_matches_active(&name, active_title) {
                return None;
            }
            if entry.file_type().ok()?.is_symlink() {
                return None;
            }
            let age = now.duration_since(last_written(&path)?).ok()?;
            if age < min_age {
                return None;
            }
            let bytes = dir_size(&path).ok()?;
            if !path.is_dir() && bytes < 5 * 1024 * 1024 {
                return None;
            }
            Some((
                age.as_secs() as u128 * bytes as u128,
                Eviction { path, bytes },
            ))
        })
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.path.cmp(&b.1.path)));

    let mut plan = Vec::new();
    let mut covered = 0u64;
    for (_, ev) in ranked {
        if covered >= need_bytes {
            break;
        }
        covered += ev.bytes;
        plan.push(ev);
    }
    plan
}

/// Backward-compatible wrapper for the older cleanup test. New production code
/// should use `prune_disk` so the active title can be protected explicitly.
#[cfg(test)]
fn cleanup_old_files(media_dir: &Path) {
    prune_disk(media_dir, "");
}

/// Recursively sum the real on-disk usage of a path tree.
///
/// Critically this uses allocated blocks (`metadata.blocks() * 512`), not
/// the logical `len()`. webtorrent-cli with `-s <file_index>` creates sparse
/// placeholder files for the unselected files in a torrent: those placeholders
/// report the full torrent file size via `metadata.len()` even though only a
/// handful of downloaded pieces actually occupy the disk. Using `len()` made
/// `check_space()` trip the 10GB cap before the torrent had downloaded
/// anything — spela would refuse to start new plays with a bogus "disk full"
/// error while `du -sh ~/media/` reported only a few GB of real usage.
pub fn dir_size(path: &Path) -> Result<u64> {
    let mut total = 0u64;
    if path.is_file() {
        // Unix reports allocated storage in 512-byte blocks regardless of the
        // filesystem's own block size, so this is the correct conversion.
        total += crate::platform::allocated_bytes(path, &path.metadata()?);
    } else if path.is_dir() {
        for entry in std::fs::read_dir(path)? {
            total += dir_size(&entry?.path())?;
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_check_space_nonexistent_dir() {
        let result = check_space(Path::new("/tmp/spela_test_nonexistent_dir_12345"));
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn test_check_space_empty_dir() {
        let dir = tempdir("check_space_empty");
        let result = check_space(&dir);
        assert!(result.is_ok());
        // The 10 GB media cap will never fire on an empty dir — but the
        // 20 GB host-filesystem safety floor is environment-dependent and
        // CAN fire on a tight test host (e.g. Mac Mini at 20 GiB free).
        // Accept either None (host has plenty of free space) or a floor
        // warning, but reject any other surprise warning text.
        let warning = result.unwrap();
        if let Some(w) = warning {
            assert!(
                w.contains("Host filesystem") && w.contains("safety floor"),
                "unexpected check_space warning: {}",
                w
            );
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_dir_size_with_files() {
        let dir = tempdir("dir_size_files");
        fs::write(dir.join("a.txt"), "hello").unwrap();
        fs::write(dir.join("b.txt"), "world!").unwrap();
        // `dir_size` reports allocated bytes (blocks * 512), so tiny files
        // round up to the filesystem's minimum allocation (usually 4KB on
        // APFS / ext4). We just need the result to be block-aligned and
        // at least as big as the logical content.
        let size = dir_size(&dir).unwrap();
        assert!(size >= 11, "dir_size should be >= logical sum (got {size})");
        #[cfg(unix)]
        assert_eq!(
            size % 512,
            0,
            "dir_size should be block-aligned (got {size})"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_dir_size_recursive() {
        let dir = tempdir("dir_size_recursive");
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(dir.join("root.txt"), "abc").unwrap();
        fs::write(sub.join("child.txt"), "defgh").unwrap();
        let size = dir_size(&dir).unwrap();
        assert!(size >= 8, "dir_size should be >= logical sum (got {size})");
        #[cfg(unix)]
        assert_eq!(
            size % 512,
            0,
            "dir_size should be block-aligned (got {size})"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_dir_size_counts_sparse_file_as_allocated_not_logical() {
        // Regression: webtorrent with `-s <file_index>` creates sparse
        // placeholder files for the unselected files in a torrent — they
        // report the full torrent file size via metadata.len() but occupy
        // almost nothing on disk. Before switching to blocks, dir_size
        // summed those logical sizes and tripped the 10GB cap before any
        // real download had happened.
        let dir = tempdir("dir_size_sparse");
        let sparse = dir.join("sparse.bin");
        let f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&sparse)
            .unwrap();
        // 100 MB logical, zero actual bytes written.
        crate::platform::sparse_len(&f, 100 * 1024 * 1024).unwrap();
        drop(f);

        // Sanity: the OS reports the logical length as 100 MB.
        assert_eq!(std::fs::metadata(&sparse).unwrap().len(), 100 * 1024 * 1024);

        // But dir_size must report nearly nothing — the sparse file should
        // occupy at most a few filesystem blocks of metadata, far below
        // the 100 MB the naive len() implementation would have returned.
        let size = dir_size(&dir).unwrap();
        assert!(
            size < 10 * 1024 * 1024,
            "sparse file must not count its logical size (got {size})"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_cleanup_old_files_preserves_new() {
        let dir = tempdir("cleanup_preserves");
        fs::write(dir.join("new.txt"), "keep me").unwrap();
        cleanup_old_files(&dir);
        assert!(dir.join("new.txt").exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// Apr 15, 2026 regression: `prune_disk` only handled directories and
    /// silently skipped top-level files. Single-file torrent releases like
    /// `The.Boys.S05E01.FLUX.mkv` and `28.Years.Later.mkv` were immortal.
    #[test]
    fn test_prune_disk_handles_top_level_files() {
        let dir = tempdir("prune_top_level_files");
        let old_file = dir.join("Ancient.Movie.2018.FLUX.mkv");
        fs::write(&old_file, vec![0u8; 1024]).unwrap();
        // Back-date to 10 days ago (past the 7-day "completed-file" threshold).
        let ten_days_ago = SystemTime::now() - Duration::from_secs(10 * 24 * 3600);
        filetime::set_file_mtime(
            &old_file,
            filetime::FileTime::from_system_time(ten_days_ago),
        )
        .ok();

        prune_disk(&dir, "NotMatching");
        assert!(
            !old_file.exists(),
            "10-day-old top-level file should have been pruned"
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// Recent top-level file (within 7 days) must survive — don't get
    /// overzealous and nuke fresh content.
    #[test]
    fn test_prune_disk_preserves_recent_top_level_file() {
        let dir = tempdir("prune_top_level_recent");
        let fresh = dir.join("Recent.Episode.2026.mkv");
        fs::write(&fresh, vec![0u8; 1024]).unwrap();
        prune_disk(&dir, "NotMatching");
        assert!(fresh.exists(), "fresh file must not be pruned");
        fs::remove_dir_all(&dir).ok();
    }

    /// The Apr 15 root-cause bug: `prune_disk(dir, "")` used to be a silent
    /// no-op because `"any".contains("")` matches every name, so every entry
    /// was skipped. A test that actually CALLS the prune path on an aged
    /// entry pins the fix.
    #[test]
    fn test_prune_disk_empty_active_title_still_prunes() {
        let dir = tempdir("prune_empty_active");
        let old_file = dir.join("Old.Movie.mkv");
        fs::write(&old_file, vec![0u8; 1024]).unwrap();
        let ten_days_ago = SystemTime::now() - Duration::from_secs(10 * 24 * 3600);
        filetime::set_file_mtime(
            &old_file,
            filetime::FileTime::from_system_time(ten_days_ago),
        )
        .ok();

        // Empty active_title used to protect everything. Now it protects nothing.
        prune_disk(&dir, "");
        assert!(
            !old_file.exists(),
            "empty active_title must not shield old files from pruning"
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// Active title protects matching entries even when they're ancient.
    #[test]
    fn test_prune_disk_respects_active_title() {
        let dir = tempdir("prune_active_protected");
        let active = dir.join("The.Boys.S05E03.mkv");
        fs::write(&active, vec![0u8; 1024]).unwrap();
        let ten_days_ago = SystemTime::now() - Duration::from_secs(10 * 24 * 3600);
        filetime::set_file_mtime(&active, filetime::FileTime::from_system_time(ten_days_ago)).ok();

        prune_disk(&dir, "The Boys S05E03");
        assert!(
            active.exists(),
            "file matching active_title must survive pruning"
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// `prune_to_fit` must evict oldest entries first until under the target
    /// cap, even when all entries are under the age-based threshold. This
    /// is the scenario that bit us on Apr 15: three recent 4GB episodes
    /// over the 10GB cap, none old enough for age-based eviction.
    #[test]
    fn test_prune_to_fit_lru_eviction() {
        let dir = tempdir("prune_to_fit_lru");

        // Create three 1MB files with staggered mtimes. The LRU (oldest)
        // should get evicted first.
        let now = SystemTime::now();
        let make = |name: &str, age_secs: u64, size_mb: usize| {
            let p = dir.join(name);
            fs::write(&p, vec![0u8; size_mb * 1024 * 1024]).unwrap();
            let mtime = now - Duration::from_secs(age_secs);
            filetime::set_file_mtime(&p, filetime::FileTime::from_system_time(mtime)).ok();
            p
        };
        let oldest = make("oldest.mkv", 3600, 6); // 6 MB, 1h old
        let middle = make("middle.mkv", 1800, 6); // 6 MB, 30 min old
        let newest = make("newest.mkv", 60, 6); // 6 MB, 1 min old

        // Cap at 15 MB — we have 18 MB, need to drop 3+ MB → evict oldest.
        prune_to_fit(&dir, "nothing-matches", 15);

        assert!(!oldest.exists(), "oldest file should be LRU-evicted");
        assert!(middle.exists(), "middle file should survive");
        assert!(newest.exists(), "newest file should survive");
        fs::remove_dir_all(&dir).ok();
    }

    /// `prune_to_fit` must never evict an entry matching the active title,
    /// even if it's the oldest.
    #[test]
    fn test_prune_to_fit_protects_active_title() {
        let dir = tempdir("prune_to_fit_active");
        let now = SystemTime::now();
        let active = {
            let p = dir.join("The.Boys.S05E03.mkv");
            fs::write(&p, vec![0u8; 6 * 1024 * 1024]).unwrap();
            let mtime = now - Duration::from_secs(3600);
            filetime::set_file_mtime(&p, filetime::FileTime::from_system_time(mtime)).ok();
            p
        };
        let newer = {
            let p = dir.join("Recent.Movie.mkv");
            fs::write(&p, vec![0u8; 6 * 1024 * 1024]).unwrap();
            let mtime = now - Duration::from_secs(60);
            filetime::set_file_mtime(&p, filetime::FileTime::from_system_time(mtime)).ok();
            p
        };
        prune_to_fit(&dir, "The Boys S05E03", 10);
        assert!(active.exists(), "active title must NEVER be evicted");
        // Newer must have been evicted since active is protected
        assert!(
            !newer.exists(),
            "newer must be evicted when active is protected"
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// 2026-11-22: the pruners used to delete as they walked, under a torrent that still
    /// held the file open, so the space stayed taken until a restart. They now only CHOOSE;
    /// the server releases the torrent and deletes. Pin that choosing deletes nothing.
    #[test]
    fn test_cap_plan_chooses_but_deletes_nothing() {
        let dir = tempdir("cap_plan_deletes_nothing");
        let old = dir.join("Old.mkv");
        fs::write(&old, vec![1u8; 6 * 1024 * 1024]).unwrap();
        let ten_days_ago = SystemTime::now() - Duration::from_secs(10 * 24 * 3600);
        filetime::set_file_mtime(&old, filetime::FileTime::from_system_time(ten_days_ago)).unwrap();

        let plan = plan_cap_prune(&dir, "nothing-matches", 1);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].path, old);
        assert!(plan[0].bytes >= 6 * 1024 * 1024);
        assert!(old.exists(), "a plan must not delete anything");
        fs::remove_dir_all(&dir).ok();
    }

    /// An entry the age plan already chose must not be counted twice, and its bytes must
    /// count toward the cap: 6 MB old (age plan) + 6 MB + 6 MB fresh = 18 MB, cap 12 MB.
    /// The age plan frees 6, leaving 12 = under the cap, so no LRU eviction follows.
    #[test]
    fn test_cap_plan_counts_age_plan_bytes_once() {
        let dir = tempdir("cap_plan_counts_once");
        let old = aged_file(&dir, "Old.mkv", 6, 10 * 24 * 3600);
        let mid = aged_file(&dir, "Mid.mkv", 6, 1800);
        let new = aged_file(&dir, "New.mkv", 6, 60);

        let plan = plan_cap_prune(&dir, "nothing-matches", 12);
        let paths: Vec<_> = plan.iter().map(|e| e.path.clone()).collect();
        assert_eq!(
            paths,
            vec![old],
            "only the aged entry; the cap is met without LRU"
        );
        assert!(mid.exists() && new.exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// Create `name` with `size_mb` of real (non-sparse) bytes, back-dated `age_secs`.
    fn aged_file(dir: &Path, name: &str, size_mb: usize, age_secs: u64) -> std::path::PathBuf {
        let p = dir.join(name);
        fs::write(&p, vec![1u8; size_mb * 1024 * 1024]).unwrap();
        let mtime = SystemTime::now() - Duration::from_secs(age_secs);
        filetime::set_file_mtime(&p, filetime::FileTime::from_system_time(mtime)).unwrap();
        p
    }

    const DAY: u64 = 24 * 3600;
    const MB: u64 = 1024 * 1024;

    /// 2026-11-22: the floor used to REFUSE a play ("17468MB free, <20480MB") while 55 GB
    /// of watched films sat in the cache. The plan must pick what to free by age AND size
    /// together: an old big file goes before a fresh one or a small one.
    #[test]
    fn test_plan_free_space_picks_oldest_and_largest_first() {
        let dir = tempdir("plan_oldest_largest");
        let _small_old = aged_file(&dir, "a.mkv", 8, 5 * DAY); // score 5d x 8MB = 40
        let _small_new = aged_file(&dir, "b.mkv", 8, DAY); // 1d x 8MB = 8
        let big_mid = aged_file(&dir, "c.mkv", 20, 3 * DAY); // 3d x 20MB = 60

        let plan = plan_free_space_eviction(&dir, "", 10 * MB, Duration::from_secs(3600));
        assert_eq!(plan.len(), 1, "20 MB covers a 10 MB need: {plan:?}");
        assert_eq!(plan[0].path, big_mid);
        assert!(plan[0].bytes >= 20 * MB);
        fs::remove_dir_all(&dir).ok();
    }

    /// Keeps adding entries, in rank order, until the need is covered, and no further.
    #[test]
    fn test_plan_free_space_stops_once_need_is_covered() {
        let dir = tempdir("plan_stops");
        let first = aged_file(&dir, "a.mkv", 8, 5 * DAY); // 40
        let second = aged_file(&dir, "c.mkv", 6, 4 * DAY); // 24
        let _kept = aged_file(&dir, "b.mkv", 8, DAY); // 8

        let plan = plan_free_space_eviction(&dir, "", 12 * MB, Duration::from_secs(3600));
        let paths: Vec<_> = plan.iter().map(|e| e.path.clone()).collect();
        assert_eq!(paths, vec![first, second]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_plan_free_space_nothing_needed_plans_nothing() {
        let dir = tempdir("plan_zero");
        aged_file(&dir, "a.mkv", 8, 5 * DAY);
        assert!(plan_free_space_eviction(&dir, "", 0, Duration::from_secs(3600)).is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    /// A download in flight (or just finished and not yet watched) is newer than the
    /// minimum age and is never planned, however large; the title being played is
    /// protected at any age.
    #[test]
    fn test_plan_free_space_protects_recent_and_active() {
        let dir = tempdir("plan_protect");
        let fresh = aged_file(&dir, "Fresh.Download.mkv", 20, 60);
        let active = aged_file(&dir, "The.Boys.S05E03.mkv", 20, 9 * DAY);
        let old = aged_file(&dir, "Old.Movie.mkv", 6, 9 * DAY);

        let plan = plan_free_space_eviction(
            &dir,
            "The Boys S05E03",
            100 * MB,
            Duration::from_secs(2 * 3600),
        );
        let paths: Vec<_> = plan.iter().map(|e| e.path.clone()).collect();
        assert_eq!(paths, vec![old], "only the old unprotected file may go");
        assert!(fresh.exists() && active.exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// A symlink must never be followed out of the media dir, and tiny helper files
    /// (subtitles) are not cache pressure.
    #[cfg(unix)]
    #[test]
    fn test_plan_free_space_skips_symlinks_and_tiny_files() {
        let dir = tempdir("plan_symlink");
        let outside = tempdir("plan_symlink_outside");
        let target = aged_file(&outside, "Precious.mkv", 20, 9 * DAY);
        std::os::unix::fs::symlink(&target, dir.join("link.mkv")).unwrap();
        aged_file(&dir, "sub.srt", 1, 9 * DAY);

        let plan = plan_free_space_eviction(&dir, "", 100 * MB, Duration::from_secs(3600));
        assert!(plan.is_empty(), "got {plan:?}");
        fs::remove_dir_all(&dir).ok();
        fs::remove_dir_all(&outside).ok();
    }

    /// A season-pack folder is one candidate, sized as the sum of its files.
    #[test]
    fn test_plan_free_space_counts_a_directory_as_one_entry() {
        let dir = tempdir("plan_dir");
        let pack = dir.join("Show.S01.2160p");
        fs::create_dir(&pack).unwrap();
        aged_file(&pack, "e1.mkv", 6, 5 * DAY);
        aged_file(&pack, "e2.mkv", 6, 5 * DAY);
        let old = SystemTime::now() - Duration::from_secs(5 * DAY);
        filetime::set_file_mtime(&pack, filetime::FileTime::from_system_time(old)).unwrap();

        let plan = plan_free_space_eviction(&dir, "", 100 * MB, Duration::from_secs(3600));
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].path, pack);
        assert!(plan[0].bytes >= 12 * MB);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_shortfall_mb_is_floor_plus_incoming_minus_free() {
        // 17468 MB free, 20480 floor, nothing incoming: 3012 MB short.
        assert_eq!(shortfall_mb(17_468, 0), 3_012);
        // The same disk, a 30 GB film coming: floor + 30720 - 17468.
        assert_eq!(shortfall_mb(17_468, 30_720), 20_480 + 30_720 - 17_468);
        // Plenty of room: nothing to free.
        assert_eq!(shortfall_mb(500_000, 30_720), 0);
    }

    fn tempdir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("spela_test_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir); // clean any stale dir
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}

/// Contiguous downloaded bytes starting at `from_byte` — the only number that tells a
/// viewer how much they can actually watch.
///
/// PERCENT-DOWNLOADED IS THE WRONG METRIC and this exists to replace it. A live 4K stall
/// on 2026-08-28 showed 32% downloaded while the contiguous run from the start was 1.12 GB,
/// which is 7 minutes of video — and playback stalled at 5:56, exactly there. "32%" told
/// Fredrik nothing; "7 minutes" would have told him to switch source immediately.
///
/// One `lseek(SEEK_HOLE)`: the kernel returns the offset of the first hole at or after the
/// given position, which for a sparsely-written torrent file IS the end of the contiguous
/// run. Measured on the server's ext4: 3 microseconds warm, so it is free on a 1 s poll and
/// needs no piece bitmap from the torrent engine (librqbit's TorrentStats does not expose
/// one).
///
/// Returns None when the platform or filesystem does not support SEEK_HOLE, so callers
/// fall back to whatever they showed before rather than displaying a wrong zero.
pub fn contiguous_from(path: &std::path::Path, from_byte: u64) -> Option<u64> {
    let f = std::fs::File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    if from_byte >= size {
        return Some(0);
    }
    // SEEK_HOLE past the last hole returns EOF, which is the correct answer for a
    // fully-downloaded file: everything ahead is contiguous.
    let hole = crate::platform::data_end(&f, from_byte, size)?;
    Some(hole.saturating_sub(from_byte))
}

/// Contiguous runway expressed in SECONDS of video, which is what a viewer can act on.
///
/// Uses the file's average bitrate (size / duration). A variable-bitrate file makes this
/// approximate, and approximate is entirely sufficient: the decision it informs is "keep
/// waiting or switch source", where minutes matter and seconds do not.
pub fn runway_secs(
    path: &std::path::Path,
    from_byte: u64,
    total_bytes: u64,
    duration_secs: f64,
) -> Option<f64> {
    if total_bytes == 0 || duration_secs <= 0.0 {
        return None;
    }
    let bytes_per_sec = total_bytes as f64 / duration_secs;
    Some(contiguous_from(path, from_byte)? as f64 / bytes_per_sec)
}

#[cfg(test)]
mod runway_tests {
    use super::*;
    use std::io::Write;

    /// A fully-written file has all of itself ahead, so the runway is the whole remainder.
    #[test]
    fn a_complete_file_is_contiguous_to_the_end() {
        let dir = std::env::temp_dir().join(format!("spela_runway_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("full.bin");
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(&vec![1u8; 1024 * 1024]).unwrap();
        drop(f);
        assert_eq!(contiguous_from(&p, 0), Some(1024 * 1024));
        // 1MB over 10s = 100KB/s, so a full megabyte is 10 seconds of runway.
        let r = runway_secs(&p, 0, 1024 * 1024, 10.0).unwrap();
        assert!((r - 10.0).abs() < 0.01, "got {r}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The case that matters: a SPARSE file, which is what a downloading torrent is. The
    /// run must stop at the hole rather than reporting the logical length — reporting the
    /// whole file here is precisely the lie that percent-downloaded tells.
    #[cfg(unix)]
    #[test]
    fn a_sparse_file_stops_at_the_first_hole() {
        let dir = std::env::temp_dir().join(format!("spela_runway_sp_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("partial.bin");
        let f = std::fs::File::create(&p).unwrap();
        crate::platform::sparse_len(&f, 8 * 1024 * 1024).unwrap(); // 8MB logical, nothing written
        drop(f);
        // Write only the first megabyte, leaving a hole behind it.
        let mut f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.write_all(&vec![7u8; 1024 * 1024]).unwrap();
        f.sync_all().unwrap();
        drop(f);

        // 2026-08-31: verify the FILESYSTEM actually made a hole before asserting that
        // we detect one. `set_len` + a partial write is a REQUEST for sparseness, not a
        // guarantee — on the dev Mac's APFS the file comes back fully allocated, so
        // `contiguous_from` correctly reports all 8MB and the assertion below failed for
        // a filesystem reason rather than a logic one. (It failed on a clean checkout of
        // HEAD too, so it was never related to the change under test.) Production runs on
        // the server/ext4, where the hole is real and this test does its job.
        //
        // st_blocks is the ground truth: a genuinely sparse 8MB file allocates far fewer
        // than 8MB of 512-byte blocks. If the FS declined to make a hole, the premise
        // does not hold and there is nothing here to assert.
        use std::os::unix::fs::MetadataExt;
        let md = std::fs::metadata(&p).unwrap();
        let allocated = md.blocks() * 512;
        let logical = 8 * 1024 * 1024;
        if allocated >= logical {
            eprintln!(
                "skipping: this filesystem did not create a hole \
                 (allocated {allocated} >= logical {logical}); nothing sparse to detect"
            );
            std::fs::remove_dir_all(&dir).ok();
            return;
        }

        match contiguous_from(&p, 0) {
            // Filesystems may round the run up to their own block granularity; what must
            // NOT happen is reporting the full 8MB logical length.
            Some(run) => assert!(
                run < logical,
                "a sparse file must not report its logical length as contiguous, got {run}"
            ),
            // A filesystem that has a hole but no SEEK_HOLE opinion returns None, and
            // callers fall back. Acceptable.
            None => {}
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_playhead_past_the_end_has_no_runway() {
        let dir = std::env::temp_dir().join(format!("spela_runway_end_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.bin");
        std::fs::write(&p, vec![1u8; 4096]).unwrap();
        assert_eq!(contiguous_from(&p, 999_999), Some(0));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn runway_needs_a_duration_and_a_size_to_mean_anything() {
        let p = std::path::Path::new("/nonexistent");
        assert_eq!(runway_secs(p, 0, 0, 10.0), None);
        assert_eq!(runway_secs(p, 0, 100, 0.0), None);
    }

    #[test]
    fn a_download_is_judged_by_its_files_not_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let ago = |hours: u64| {
            filetime::FileTime::from_system_time(
                SystemTime::now() - Duration::from_secs(hours * 3600),
            )
        };
        // Still arriving: an old folder with a file written just now.
        let arriving = dir.path().join("Arriving");
        std::fs::create_dir(&arriving).unwrap();
        let f = std::fs::File::create(arriving.join("a.mkv")).unwrap();
        f.set_len(64 * 1024 * 1024).unwrap();
        filetime::set_file_mtime(&arriving, ago(48)).unwrap();
        // Finished two days ago, never cast, so no marker: seven days, not one.
        let finished = dir.path().join("Finished");
        std::fs::create_dir(&finished).unwrap();
        std::fs::write(finished.join("b.mkv"), vec![7u8; 1 << 20]).unwrap();
        filetime::set_file_mtime(finished.join("b.mkv"), ago(48)).unwrap();
        filetime::set_file_mtime(&finished, ago(48)).unwrap();
        // Abandoned half way two days ago.
        let abandoned = dir.path().join("Abandoned");
        std::fs::create_dir(&abandoned).unwrap();
        let f = std::fs::File::create(abandoned.join("c.mkv")).unwrap();
        f.set_len(64 * 1024 * 1024).unwrap();
        drop(f);
        filetime::set_file_mtime(abandoned.join("c.mkv"), ago(48)).unwrap();
        filetime::set_file_mtime(&abandoned, ago(48)).unwrap();

        let planned: Vec<_> = plan_age_prune(dir.path(), "")
            .into_iter()
            .map(|e| e.path)
            .collect();
        assert_eq!(planned, vec![abandoned]);
    }
}
