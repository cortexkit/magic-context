use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::ERROR_REPARSE_POINT_ENCOUNTERED;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
    FILE_SHARE_WRITE,
};

use crate::storage_paths::MODULE_DIR;
use crate::windows_file::{information, FileInformation};

const SIDECARS: [&str; 3] = ["wal", "shm", "journal"];

pub(super) struct DataDir {
    pub(super) path: PathBuf,
    _guards: [File; 3],
}

impl DataDir {
    pub(super) fn open(home: &Path) -> io::Result<Option<Self>> {
        let Some(home_guard) = directory(home)? else {
            return Ok(None);
        };
        let fleet = home.join("cortexkit");
        let Some(fleet_guard) = directory(&fleet)? else {
            return Ok(None);
        };
        let path = fleet.join(MODULE_DIR);
        let Some(data_guard) = directory(&path)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            path,
            _guards: [home_guard, fleet_guard, data_guard],
        }))
    }

    pub(super) fn regular_file(&self, name: &str) -> io::Result<Option<File>> {
        regular_file(&self.path.join(name))
    }

    pub(super) fn journal_file(&self, path: &Path) -> io::Result<Option<File>> {
        let folder = self.path.join(path.parent().expect("journal parent"));
        let Some(_folder_guard) = directory(&folder)? else {
            return Ok(None);
        };
        regular_file(&self.path.join(path))
    }

    pub(super) fn sidecars(&self, db: &str) -> Sidecars {
        let mut result = Sidecars::default();
        for suffix in SIDECARS {
            match entry(&self.path.join(sidecar(db, suffix)), Access::Attributes) {
                Ok(Some(_)) => result.present.push(suffix),
                Ok(None) => (),
                Err(_) => result.lookup_failed += 1,
            }
        }
        result
    }

    pub(super) fn backups(&self, stop: impl Fn() -> bool) -> BackupScan {
        let mut scan = BackupScan::default();
        for name in ["backups", "specimens"] {
            if scan.stop(&stop) {
                break;
            }
            scan.entry(&self.path.join(name), true, &stop);
        }
        scan
    }
}

enum Access {
    Attributes,
    List,
    Read,
}

fn entry(path: &Path, access: Access) -> io::Result<Option<(File, FileInformation)>> {
    let mut options = OpenOptions::new();
    // Directory guards omit share-delete to prevent renames while children are
    // inspected. Other readers and writers can keep using the live stores.
    options
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
    match access {
        Access::Attributes => options.access_mode(FILE_READ_ATTRIBUTES),
        // The directory guards hold list access, not just attribute access.
        Access::List => options.access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES),
        Access::Read => options.read(true),
    };
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let info = information(&file)?;
    if info.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::from_raw_os_error(REPARSE_ERROR));
    }
    Ok(Some((file, info)))
}

const REPARSE_ERROR: i32 = ERROR_REPARSE_POINT_ENCOUNTERED as i32;

pub(super) fn is_reparse_error(error: &io::Error) -> bool {
    error.raw_os_error() == Some(REPARSE_ERROR)
}

fn directory(path: &Path) -> io::Result<Option<File>> {
    match entry(path, Access::List)? {
        Some((file, info)) if info.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 => Ok(Some(file)),
        Some(_) => Err(io::ErrorKind::NotADirectory.into()),
        None => Ok(None),
    }
}

fn regular_file(path: &Path) -> io::Result<Option<File>> {
    match entry(path, Access::Read)? {
        Some((file, info)) if info.is_regular() => Ok(Some(file)),
        Some(_) => Err(io::ErrorKind::InvalidData.into()),
        None => Ok(None),
    }
}

pub(super) fn sidecar(db: &str, suffix: &str) -> OsString {
    format!("{db}-{suffix}").into()
}

#[derive(Default)]
pub(super) struct Sidecars {
    pub(super) present: Vec<&'static str>,
    pub(super) lookup_failed: u64,
}

impl Sidecars {
    pub(super) fn clear(&self) -> bool {
        self.present.is_empty() && self.lookup_failed == 0
    }
}

#[derive(Default)]
pub(super) struct Walk {
    pub(super) examined: u64,
    pub(super) timed_out: bool,
    pub(super) open_failed: u64,
    pub(super) list_failed: u64,
}

#[derive(Default)]
pub(super) struct BackupScan {
    pub(super) walk: Walk,
    pub(super) bytes: u64,
    pub(super) count: u64,
}

impl BackupScan {
    fn stop(&mut self, stop: &impl Fn() -> bool) -> bool {
        self.walk.timed_out |= stop();
        self.walk.timed_out
    }

    fn entry(&mut self, path: &Path, directory_only: bool, stop: &impl Fn() -> bool) {
        let (observed, first) = match entry(path, Access::Attributes) {
            Ok(Some((file, info))) => {
                self.walk.examined += 1;
                if info.attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
                    if !directory_only && info.is_regular() {
                        self.count += 1;
                        self.bytes = self.bytes.saturating_add(info.len);
                    }
                    return;
                }
                (file, info)
            }
            Ok(None) => return,
            Err(_) => {
                self.walk.open_failed += 1;
                return;
            }
        };
        let _guard = match entry(path, Access::List) {
            Ok(Some((file, info)))
                if info.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
                    && info.identity == first.identity =>
            {
                file
            }
            Ok(None) => return,
            _ => {
                self.walk.open_failed += 1;
                return;
            }
        };
        drop(observed);
        let Ok(mut children) = fs::read_dir(path) else {
            self.walk.list_failed += 1;
            return;
        };
        while !self.stop(stop) {
            match children.next() {
                Some(Ok(child)) => self.entry(&child.path(), false, stop),
                Some(Err(_)) => {
                    self.walk.list_failed += 1;
                    break;
                }
                None => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_doctor_holds_a_directory_in_place_during_the_scan() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("checked");
        let renamed = temp.path().join("renamed");
        fs::create_dir(&dir).unwrap();
        let guard = directory(&dir).unwrap().unwrap();
        fs::rename(&dir, &renamed).expect_err("the guarded folder must not be renameable");
        drop(guard);
        fs::rename(&dir, &renamed)
            .expect("the doctor allows renames again after releasing the guard");
    }
}
