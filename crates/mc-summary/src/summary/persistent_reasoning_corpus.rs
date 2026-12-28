use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[cfg(test)]
use cortexkit_role_llm_runner::wire::read_reply;
#[cfg(test)]
use serde::de::DeserializeOwned;

pub fn corpus(version: &str) -> Option<PathBuf> {
    let path = Path::new(env!("MC_MODULE_MANIFEST_DIR")).join(format!(
        "../../corpus-readonly/broca-persistent-reasoning-v{version}"
    ));
    match std::fs::metadata(&path) {
        Ok(metadata) => {
            assert!(metadata.is_dir(), "{} is not a directory", path.display());
            Some(path)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            eprintln!("skipping: shared corpus absent at {}", path.display());
            None
        }
        Err(error) => panic!("{}: {error}", path.display()),
    }
}

pub fn sample(dir: &Path, name: &str) -> Vec<u8> {
    let path = dir.join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

#[cfg(test)]
pub(super) fn reply<T: DeserializeOwned>(dir: &Path, name: &str) -> T {
    read_reply(&sample(dir, name))
        .unwrap_or_else(|error| panic!("{}: {error:?}", dir.join(name).display()))
}
