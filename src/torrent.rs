// Apr 30, 2026 — slimmed down for v3.3.0 (librqbit-only).
//
// Pre-v3.3.0 this module wrapped the `webtorrent-cli` Node subprocess
// (`start_webtorrent`, `check_progress`, the webtorrent.pid plumbing,
// `stop_by_pid_file`, `save_pid`, `kill_all_webtorrent`,
// `kill_webtorrent_except`). Phase 3 deleted all of that — librqbit is
// in-process and lifecycle goes through `TorrentEngine::stop`. Cf. commit
// `a583c05` (Phase 1 foundation), `435f2ca` (Phase 2 wire-up), and the
// hard-won-lesson entry in CLAUDE.md § "webtorrent-cli weak peer discovery".
//
// What's left here is the generic process-PID utilities that the rest of
// spela still needs for **ffmpeg** lifecycle (the transcoder is still a
// subprocess).
//
// Nothing is stopped for having another program's name in its command line: a sweep for
// old `webtorrent` workers ran at every start until 2026-12-30, months after the last
// one, and would have stopped any program, editor or search that mentioned the word.

use std::collections::HashSet;

// Match BOTH the legacy fragmented-MP4 path (transcoded_aac.mp4, retained
// for the Custom Cast Receiver flow) AND the Apr 15, 2026 HLS path
// (transcoded_hls/ directory containing playlist.m3u8 + segments). Either
// signature should be enough to fingerprint a spela-owned ffmpeg child
// without sweeping unrelated ffmpeg processes on the host.
const SPELA_FFMPEG_PROCESS_PATTERN: &str =
    "ffmpeg.*transcoded_aac\\.mp4|transcoded_aac\\.mp4|ffmpeg.*transcoded_hls|transcoded_hls/playlist\\.m3u8";

/// Kill a process by PID (SIGTERM).
pub fn kill_pid(pid: u32) {
    crate::platform::terminate(pid);
}

/// Check if a process is running (signal 0).
pub unsafe fn kill_check(pid: u32) -> bool {
    crate::platform::is_alive(pid)
}

/// Kill Spela-owned ffmpeg workers that write the transient transcode artifact
/// (`spela kill-workers`, the emergency path in OPERATIONS.md). Sends SIGTERM and does
/// not delete media or mutate playback state.
pub fn kill_spela_ffmpeg_workers() -> Vec<u32> {
    kill_matching(SPELA_FFMPEG_PROCESS_PATTERN, &[])
}

/// Liveness check: is an ffmpeg producing HLS segments under `dir` right now?
/// This is the ground truth for "user is watching something" — if ffmpeg is
/// dead, the cast pipeline is dead regardless of what the torrent engine says
/// or what `app_state.current.pid` claims. Under `dir`, since a second spela on
/// the same machine has ffmpegs of its own.
///
/// Used by `handle_status` to replace the legacy
/// `is_process_running(current.pid)` check, which compared a librqbit
/// torrent ID (small u32 like 4/5/6) to the OS PID space — only
/// "worked" when the torrent ID happened to match a live OS process,
/// otherwise reported `process_dead` even with a perfectly healthy
/// stream. May 6, 2026 incident: status returned `process_dead` while
/// ffmpeg was actively encoding S05E06 to Fredriks TV. Ruby read the
/// dead-status, narrated failure, retried, narrated success, retried,
/// loop.
pub fn ffmpeg_alive_under(dir: &std::path::Path) -> bool {
    !crate::platform::ffmpegs_writing(dir).is_empty()
}

fn pids_matching(pattern: &str) -> Vec<u32> {
    crate::platform::pids_matching(pattern)
}

fn kill_matching(pattern: &str, allowed_pids: &[u32]) -> Vec<u32> {
    let allowed: HashSet<u32> = allowed_pids
        .iter()
        .copied()
        .filter(|pid| *pid > 0)
        .collect();
    let self_pid = std::process::id();
    let mut killed = Vec::new();
    for pid in pids_matching(pattern) {
        if pid == self_pid || allowed.contains(&pid) || unsafe { !kill_check(pid) } {
            continue;
        }
        kill_pid(pid);
        killed.push(pid);
    }
    killed
}

#[cfg(test)]
mod tests {
    #[test]
    fn parse_pgrep_pids_ignores_non_pid_lines() {
        assert_eq!(
            crate::platform::parse_pids("123\nnot-a-pid\n456 ffmpeg\n0\n"),
            vec![123, 456]
        );
    }
}
