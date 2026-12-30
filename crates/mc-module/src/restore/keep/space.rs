use std::{fmt, fs, io, path::Path};

pub(super) const PREFIX: &str = ".mc-restore-";

/// Remove what an interrupted copy left in `folder`, the stores' own.
pub(in crate::restore) fn sweep(folder: &Path) -> io::Result<()> {
    match fs::symlink_metadata(folder) {
        Ok(meta) if meta.is_dir() => (),
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(PREFIX) && entry.file_type()?.is_dir() {
            // remove_dir_all does not follow symlinks inside the directory.
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

#[derive(Debug)]
pub(in crate::restore) struct Shortfall {
    pub needs_bytes: u64,
    pub free_bytes: u64,
}

impl fmt::Display for Shortfall {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "needs_bytes={}, free_bytes={}",
            self.needs_bytes, self.free_bytes
        )
    }
}

impl std::error::Error for Shortfall {}

#[derive(Debug)]
struct FullWhileOpening(String);

impl fmt::Display for FullWhileOpening {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for FullWhileOpening {}

pub(in crate::restore) fn opening<T>(result: Result<T, String>) -> super::Result<T> {
    // The store openers return display text, not the SQLite error. Recognize
    // SQLite's exact FULL message at that boundary, where migrations write.
    result.map_err(|error| {
        let detail = error.rsplit(": ").next().unwrap_or(&error);
        if detail == "database or disk is full" {
            FullWhileOpening(error).into()
        } else {
            error.into()
        }
    })
}

pub(in crate::restore) fn opening_typed<T>(
    result: Result<T, mc_db::startup_error::StartupError>,
) -> super::Result<T> {
    match result {
        Ok(opened) => Ok(opened),
        Err(mc_db::startup_error::StartupError::Other(error)) => opening(Err(error)),
        Err(damage) => Err(damage.into()),
    }
}

#[cfg(test)]
thread_local! {
    /// What a test says is free on the disk.
    pub(super) static FREE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn free(folder: &Path) -> io::Result<u64> {
    #[cfg(test)]
    if let Some(bytes) = FREE.get() {
        return Ok(bytes);
    }
    available(folder)
}

#[cfg(unix)]
pub(crate) fn available(folder: &Path) -> io::Result<u64> {
    let stats = nix::sys::statvfs::statvfs(folder)?;
    Ok(
        (stats.blocks_available() as u128 * stats.fragment_size() as u128)
            .try_into()
            .unwrap_or(u64::MAX),
    )
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn available(folder: &Path) -> io::Result<u64> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let folder: Vec<u16> = folder
        .canonicalize()?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let mut free = 0;
    // SAFETY: the folder's name ends with NUL and lives through the call, and
    // `free` is writable. The other two counts are optional and not asked for.
    if unsafe { GetDiskFreeSpaceExW(folder.as_ptr(), &mut free, ptr::null_mut(), ptr::null_mut()) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(free)
}

pub(super) fn check(folder: &Path, needs_bytes: u64) -> super::Result<()> {
    let free_bytes = free(folder)?;
    if needs_bytes > free_bytes {
        return Err(Shortfall {
            needs_bytes,
            free_bytes,
        }
        .into());
    }
    Ok(())
}

pub(super) fn during_copy<T>(
    folder: &Path,
    needs_bytes: u64,
    copy: impl FnOnce() -> super::Result<T>,
) -> super::Result<T> {
    copy().map_err(|error| {
        if is_full(error.as_ref()) {
            if let Ok(free_bytes) = free(folder) {
                return Shortfall {
                    needs_bytes,
                    free_bytes,
                }
                .into();
            }
        }
        error
    })
}

pub(in crate::restore) fn is_full(error: &(dyn std::error::Error + 'static)) -> bool {
    error.is::<Shortfall>()
        || error.is::<FullWhileOpening>()
        || error
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(|error| error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull))
        || error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::StorageFull)
        || error.source().is_some_and(is_full)
}

#[cfg(test)]
#[test]
fn restore_space_check_reports_both_sizes_and_recognizes_later_disk_full() {
    let folder = tempfile::tempdir().unwrap();
    let error = check(folder.path(), u64::MAX).unwrap_err();
    let space = error.downcast_ref::<Shortfall>().unwrap();
    assert_eq!(space.needs_bytes, u64::MAX);
    assert!(space.free_bytes < space.needs_bytes && is_full(error.as_ref()));
    assert!(check(folder.path(), 0).is_ok());
    assert!(is_full(&io::Error::from(io::ErrorKind::StorageFull)));
    assert!(is_full(&rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
        None,
    )));
    assert!(!is_full(&io::Error::from(io::ErrorKind::PermissionDenied)));
}
