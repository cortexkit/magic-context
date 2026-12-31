use std::{collections::BTreeMap, fs, io, io::Write as _, path::Path};

use serde::{Deserialize, Serialize};

const NAME: &str = "format-floor.json";

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FormatFloor {
    floors: BTreeMap<String, u64>,
}

/// Publish the format floor before changing capture. Keep the prior file if
/// parsing, writing or syncing the replacement fails.
pub(super) fn raise(db: &Path) -> io::Result<()> {
    let dir = db
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let path = dir.join(NAME);
    let mut floor: FormatFloor = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => FormatFloor::default(),
        Err(error) => return Err(error),
    };
    let current = floor.floors.entry("shared-memories".into()).or_default();
    *current = (*current).max(1);
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut temp, &floor).map_err(io::Error::other)?;
    writeln!(temp)?;
    temp.as_file().sync_all()?;
    #[cfg(not(windows))]
    temp.persist(&path).map_err(|error| error.error)?;
    #[cfg(windows)]
    mc_base::private_permissions::rename_write_through(temp.path(), &path, true)?;
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_keeps_higher_and_unknown_floors_and_refuses_a_malformed_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NAME);
        let db = dir.path().join("mc.db");
        raise(&db).unwrap();
        let floors =
            |path| -> FormatFloor { serde_json::from_slice(&fs::read(path).unwrap()).unwrap() };
        assert_eq!(floors(&path).floors["shared-memories"], 1);
        fs::write(&path, br#"{"floors":{"shared-memories":3,"other":4}}"#).unwrap();
        raise(&db).unwrap();
        assert_eq!(
            floors(&path).floors,
            BTreeMap::from([("other".into(), 4), ("shared-memories".into(), 3)])
        );
        for malformed in [r#"{"other":1}"#, r#"{"floors":{"other":-2}}"#, "[]", "{"] {
            fs::write(&path, malformed).unwrap();
            assert!(raise(&db).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), malformed);
        }
    }
}
