use std::borrow::Cow;
use std::io;
use std::path::{Path, PathBuf};

/// Use this for Git and comparisons with Git paths; keep both sides of filesystem containment checks natively canonical.
pub(super) fn canonicalize_for_git(path: &Path) -> io::Result<PathBuf> {
    let real = path.canonicalize()?;
    match git_compatible(&real) {
        Cow::Borrowed(path) if path == real => Ok(real),
        path => Ok(path.into_owned()),
    }
}

/// Drop a Windows verbatim prefix only when the ordinary spelling names the same path.
pub(super) fn git_compatible(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    if let Some(ordinary) = ordinary_windows_path(path) {
        return ordinary;
    }
    Cow::Borrowed(path)
}

#[cfg(windows)]
fn ordinary_windows_path(path: &Path) -> Option<Cow<'_, Path>> {
    use std::path::{Component, Prefix};

    let text = path.to_str()?;
    if text.encode_utf16().count() > 260 {
        return None;
    }
    let rest = text.strip_prefix(r"\\?\")?;
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return None;
    };
    let ordinary = match prefix.kind() {
        Prefix::VerbatimDisk(_) if path.has_root() && rest.as_bytes().get(2) == Some(&b'\\') => {
            Cow::Borrowed(Path::new(rest))
        }
        Prefix::VerbatimUNC(server, share)
            if ordinary_component(server.to_str()?) && ordinary_component(share.to_str()?) =>
        {
            Cow::Owned(PathBuf::from(format!(r"\\{}", rest.strip_prefix(r"UNC\")?)))
        }
        _ => return None,
    };
    parts
        .all(|part| match part {
            Component::RootDir => true,
            Component::Normal(name) => name.to_str().is_some_and(ordinary_component),
            _ => false,
        })
        .then_some(ordinary)
}

#[cfg(windows)]
fn ordinary_component(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with([' ', '.'])
        || name.bytes().any(|b| {
            matches!(
                b,
                0..=31 | b'<' | b'>' | b':' | b'"' | b'/' | b'\\' | b'|' | b'?' | b'*'
            )
        })
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    !matches!(
        upper.as_str(),
        "AUX" | "CON" | "NUL" | "PRN" | "CONIN$" | "CONOUT$"
    ) && !upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}
