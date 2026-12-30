//! The few things that differ between Unix and Windows: how much of a file is
//! really on disk, how long it runs without a gap, free space, and processes.

use std::path::Path;

/// Bytes of the file that occupy the disk. A half-downloaded (sparse) torrent
/// file reports its full length but holds less.
#[cfg(unix)]
pub fn allocated_bytes(_path: &Path, meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    // 512-byte units regardless of the filesystem's block size.
    meta.blocks() * 512
}

#[cfg(windows)]
pub fn allocated_bytes(path: &Path, meta: &std::fs::Metadata) -> u64 {
    use windows_sys::Win32::Foundation::{GetLastError, NO_ERROR};
    use windows_sys::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};
    if !meta.is_file() {
        return 0;
    }
    let wide = wide(path);
    let mut high = 0u32;
    // SAFETY: `wide` is NUL-terminated and lives across both calls.
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    if low == INVALID_FILE_SIZE && unsafe { GetLastError() } != NO_ERROR {
        return 0;
    }
    (u64::from(high) << 32) | u64::from(low)
}

#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Offset where the data starting at `from` ends (the next gap, or the end).
/// `None` when the filesystem cannot say.
#[cfg(unix)]
pub fn data_end(f: &std::fs::File, from: u64, _size: u64) -> Option<u64> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: the descriptor is open for the duration of the call.
    let hole = unsafe { libc::lseek(f.as_raw_fd(), from as i64, libc::SEEK_HOLE) };
    (hole >= 0).then_some(hole as u64)
}

#[cfg(windows)]
pub fn data_end(f: &std::fs::File, from: u64, size: u64) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_MORE_DATA};
    use windows_sys::Win32::System::Ioctl::{
        FILE_ALLOCATED_RANGE_BUFFER, FSCTL_QUERY_ALLOCATED_RANGES,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    let query = FILE_ALLOCATED_RANGE_BUFFER {
        FileOffset: from as i64,
        Length: (size - from) as i64,
    };
    let mut first = FILE_ALLOCATED_RANGE_BUFFER {
        FileOffset: 0,
        Length: 0,
    };
    let mut returned = 0u32;
    // SAFETY: both buffers are valid for the sizes passed; the call is synchronous.
    let ok = unsafe {
        DeviceIoControl(
            f.as_raw_handle() as _,
            FSCTL_QUERY_ALLOCATED_RANGES,
            (&query as *const FILE_ALLOCATED_RANGE_BUFFER).cast(),
            std::mem::size_of_val(&query) as u32,
            (&mut first as *mut FILE_ALLOCATED_RANGE_BUFFER).cast(),
            std::mem::size_of_val(&first) as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    // Only the first range is wanted, so "there are more" is an answer too.
    if ok == 0 && unsafe { GetLastError() } != ERROR_MORE_DATA {
        return None;
    }
    if returned == 0 || first.FileOffset as u64 > from {
        return Some(from);
    }
    Some(((first.FileOffset + first.Length) as u64).min(size))
}

/// Free space on the filesystem holding `path`, in MB.
#[cfg(unix)]
pub fn free_mb(path: &Path) -> Option<u64> {
    // `df -P`: POSIX output, no line wrapping; 1K blocks.
    let output = std::process::Command::new("df")
        .args(["-Pk"])
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?;
    let available: u64 = text
        .lines()
        .nth(1)?
        .split_whitespace()
        .nth(3)?
        .parse()
        .ok()?;
    Some(available / 1024)
}

#[cfg(windows)]
pub fn free_mb(path: &Path) -> Option<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide = wide(path);
    let mut available = 0u64;
    // SAFETY: `wide` is NUL-terminated; unused out-pointers may be null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(available / (1024 * 1024))
}

#[cfg(unix)]
pub fn terminate(pid: u32) {
    // SAFETY: kill() has no memory effects.
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
}

#[cfg(windows)]
pub fn terminate(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output();
}

#[cfg(unix)]
pub fn is_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(windows)]
pub fn is_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: the handle is checked for null and closed.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code);
        CloseHandle(h);
        ok != 0 && code == STILL_ACTIVE as u32
    }
}

/// PIDs whose command line matches `pattern` (a regular expression).
pub fn pids_matching(pattern: &str) -> Vec<u32> {
    #[cfg(unix)]
    let output = std::process::Command::new("pgrep")
        .args(["-f", pattern])
        .output();
    // The pattern travels in the environment, so it needs no quoting, and the
    // query leaves itself out of the answer.
    #[cfg(windows)]
    let output = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "Get-CimInstance Win32_Process | Where-Object { $_.ProcessId -ne $PID -and \
             $_.CommandLine -match $env:SPELA_PATTERN } | ForEach-Object { $_.ProcessId }",
        ])
        .env("SPELA_PATTERN", pattern)
        .output();
    match output {
        Ok(o) => parse_pids(&String::from_utf8_lossy(&o.stdout)),
        Err(_) => Vec::new(),
    }
}

pub fn parse_pids(output: &str) -> Vec<u32> {
    output
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter_map(|pid| pid.parse::<u32>().ok())
        .filter(|pid| *pid > 0)
        .collect()
}

/// The ffmpeg processes that are writing under `dir`.
pub fn ffmpegs_writing(dir: &Path) -> Vec<u32> {
    let dir = dir.to_string_lossy();
    #[cfg(windows)]
    let dir = path_pattern(&dir);
    pids_matching(&format!("ffmpeg.*{dir}"))
}

/// Kill ffmpeg processes that are writing under `dir`.
pub fn kill_ffmpeg_writing(dir: &Path) {
    #[cfg(unix)]
    let _ = std::process::Command::new("pkill")
        .args(["-9", "-f", &format!("ffmpeg.*{}", dir.to_string_lossy())])
        .output();
    #[cfg(windows)]
    for pid in ffmpegs_writing(dir) {
        terminate(pid);
    }
}

/// A regular expression for a Windows path, matching either slash.
#[cfg(windows)]
fn path_pattern(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            '\\' | '/' => out.push_str(r"[\\/]"),
            '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// A file of `len` bytes holding nothing, as the torrent library creates one.
/// Unix leaves the gap by itself; NTFS only for a file marked sparse first.
#[cfg(test)]
pub fn sparse_len(f: &std::fs::File, len: u64) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        let mut returned = 0u32;
        // SAFETY: an open handle, no buffers, synchronous.
        let ok = unsafe {
            DeviceIoControl(
                f.as_raw_handle() as _,
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    f.set_len(len)
}

#[cfg(test)]
mod download_file_tests {
    /// A torrent's file is created at full length before anything has arrived.
    /// It must never be taken for a finished download, on NTFS either, where a
    /// file is only sparse if the torrent library marks it so.
    #[tokio::test]
    async fn a_new_download_holds_no_bytes_until_they_arrive() {
        use std::io::Write;
        const LEN: usize = 64 * 1024 * 1024;
        const HEAD: usize = 1024 * 1024;
        let source = tempfile::tempdir().unwrap();
        let downloads = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("film.mkv"), vec![7u8; LEN]).unwrap();
        let torrent = librqbit::create_torrent(
            &source.path().join("film.mkv"),
            librqbit::CreateTorrentOptions::default(),
        )
        .await
        .unwrap();
        let session = librqbit::Session::new_with_opts(
            downloads.path().to_path_buf(),
            librqbit::SessionOptions {
                disable_dht: true,
                disable_dht_persistence: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let handle = session
            .add_torrent(
                librqbit::AddTorrent::from_bytes(torrent.as_bytes().unwrap()),
                None,
            )
            .await
            .unwrap()
            .into_handle()
            .unwrap();
        handle.wait_until_initialized().await.unwrap();

        let path = downloads.path().join("film.mkv");
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.len(), LEN as u64);
        assert!(super::allocated_bytes(&path, &meta) < HEAD as u64);
        assert_eq!(crate::disk::contiguous_from(&path, 0), Some(0));

        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all(&vec![7u8; HEAD]).unwrap();
        file.sync_all().unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert!(super::allocated_bytes(&path, &meta) < LEN as u64);
        let run = crate::disk::contiguous_from(&path, 0).unwrap();
        assert!(
            (HEAD as u64..=(HEAD + 65536) as u64).contains(&run),
            "{run}"
        );
    }
}
