//! ディスクの空き容量.

use std::path::Path;

/// `path` があるディスクの、このユーザーが使える空き容量(バイト). `path` がまだなければ、あるところまで親をたどる
pub fn free_space(path: &Path) -> std::io::Result<u64> {
    let dir = path.ancestors().find(|p| p.exists()).unwrap_or(path);
    imp(dir)
}

#[cfg(unix)]
fn imp(dir: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c は NUL で終わる文字列、st は書き込める領域
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)]
    Ok((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

#[cfg(windows)]
fn imp(dir: &Path) -> std::io::Result<u64> {
    let name = windows::core::HSTRING::from(dir.as_os_str());
    let mut free = 0u64;
    // SAFETY: name は NUL で終わる文字列、free は書き込める領域
    unsafe { windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(&name, Some(&raw mut free), None, None) }
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(free)
}

#[cfg(test)]
mod tests {
    #[test]
    fn 空き容量を読める() {
        let dir = std::env::temp_dir();
        assert!(super::free_space(&dir).unwrap() > 0);
        // まだないパスでも、親のディスクで答える
        assert!(super::free_space(&dir.join("まだない/フォルダ")).unwrap() > 0);
    }
}
