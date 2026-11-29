use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;

use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DEVICE,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
};

pub(crate) struct FileInformation {
    pub(crate) attributes: u32,
    pub(crate) identity: (u32, u64),
    pub(crate) len: u64,
}

impl FileInformation {
    pub(crate) fn is_regular(&self) -> bool {
        self.attributes
            & (FILE_ATTRIBUTE_DEVICE | FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
            == 0
    }
}

#[allow(unsafe_code)]
pub(crate) fn information(file: &File) -> io::Result<FileInformation> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the borrowed File keeps the handle live and info is writable for
    // the duration of the call. Query the handle so a rename or replacement
    // cannot change which object we identify.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let combine = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    Ok(FileInformation {
        attributes: info.dwFileAttributes,
        identity: (
            info.dwVolumeSerialNumber,
            combine(info.nFileIndexHigh, info.nFileIndexLow),
        ),
        len: combine(info.nFileSizeHigh, info.nFileSizeLow),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn windows_file_identity_matches_for_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let alias = dir.path().join("alias");
        let first = File::create(&source).unwrap();
        fs::hard_link(source, &alias).expect("create a hard-link alias of the source");
        let second = File::open(alias).unwrap();
        assert_eq!(
            information(&first).unwrap().identity,
            information(&second).unwrap().identity,
            "a hard link must have the original file's Windows ID"
        );
    }

    #[test]
    fn windows_file_identity_differs_for_separate_files() {
        let dir = tempfile::tempdir().unwrap();
        let first = File::create(dir.path().join("first")).unwrap();
        let second = File::create(dir.path().join("second")).unwrap();
        assert_ne!(
            information(&first).unwrap().identity,
            information(&second).unwrap().identity,
            "two distinct empty files on the same volume must have different Windows IDs"
        );
    }
}
