//! File guards shared by the retire and harness-switch rehearsals.

use std::path::{Path, PathBuf};

/// The sidecar files SQLite may keep beside a database.
pub(crate) const SIDECARS: &[&str] = &["-wal", "-shm", "-journal"];

/// Where the copies must be: `target/scratch/` of this checkout.
pub(crate) fn scratch_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/scratch")
}

/// The folders of a person's live stores, which a rehearsal never opens.
fn live_folders(home: &Path) -> Vec<PathBuf> {
    let mut folders = vec![
        home.join(".local/share/cortexkit"),
        home.join(".config/cortexkit"),
    ];
    for (name, under) in [
        ("XDG_DATA_HOME", "cortexkit"),
        ("XDG_CONFIG_HOME", "cortexkit"),
    ] {
        if let Some(base) = std::env::var_os(name) {
            folders.push(PathBuf::from(base).join(under));
        }
    }
    folders
        .into_iter()
        .map(|folder| folder.canonicalize().unwrap_or(folder))
        .collect()
}

/// Refuse a file that is a symbolic link or has more than one name.
pub(crate) fn plain_file(path: &Path, what: &str) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("{what} {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "refusing {what} {}: it is a symbolic link",
            path.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!(
            "refusing {what} {}: it is not a regular file",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(format!(
                "refusing {what} {}: it has {} names (a hard link)",
                path.display(),
                meta.nlink()
            ));
        }
    }
    Ok(())
}

/// The copy at `given`, once it passes every guard: an absolute path that
/// is already canonical (no link or `..` on the way), under `scratch`, not
/// inside a live folder of `home`, and a plain file whose sidecars are
/// plain files too.
pub(crate) fn guarded_copy(given: &str, scratch: &Path, home: &Path) -> Result<PathBuf, String> {
    let path = PathBuf::from(given);
    if !path.is_absolute() {
        return Err(format!("refusing {given}: not an absolute path"));
    }
    plain_file(&path, "the store copy")?;
    let real = path
        .canonicalize()
        .map_err(|error| format!("{given}: {error}"))?;
    if real != path {
        return Err(format!(
            "refusing {given}: not its canonical path ({})",
            real.display()
        ));
    }
    for live in live_folders(home) {
        if real.starts_with(&live) {
            return Err(format!(
                "refusing {given}: it is inside the live folder {}",
                live.display()
            ));
        }
    }
    let scratch = scratch
        .canonicalize()
        .map_err(|error| format!("{}: {error}", scratch.display()))?;
    if !real.starts_with(&scratch) || real == scratch {
        return Err(format!("refusing {given}: not under {}", scratch.display()));
    }
    for sidecar in SIDECARS {
        let side = sidecar_of(&real, sidecar);
        if std::fs::symlink_metadata(&side).is_ok() {
            plain_file(&side, "the sidecar")?;
        }
    }
    Ok(real)
}

pub(crate) fn sidecar_of(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}
