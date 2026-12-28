//! The `<project-docs>` m0 sub-block: read the repo's ARCHITECTURE.md + STRUCTURE.md,
//! canonicalize, render the block, and hash the canonical content.
//!
//! Faithful port of `project-docs-hash.ts`. The rendered block is part of the trusted
//! m0 baseline, so the security guards are load-bearing and ported verbatim:
//!  - the docs are checked without following links and must be a
//!    regular file (a symlinked doc — e.g. pointed at ~/.ssh/id_rsa to exfiltrate it
//!    into the prompt — fingerprints as absent and is skipped),
//!  - a size cap rejects an oversized doc before it can blow up the prompt,
//!  - the read handle must identify the file the first check saw; the read stops one
//!    byte past the cap so content that grew beyond it can still be rejected.
//!
//! Editing docs does not trigger a rebuild of the cached prompt prefix.
//! Reread the docs when another trigger rebuilds the baseline, and reuse
//! the previously rendered block between rebuilds.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::Path;

const PROJECT_DOC_FILES: [&str; 2] = ["ARCHITECTURE.md", "STRUCTURE.md"];
const PROJECT_DOCS_DELIMITER: &str = "\n\n---\n\n";
/// The most bytes one project document may hold; a larger one is left out
/// whole. The curate tasks hold the workspace guidance to the same limit.
pub const MAX_PROJECT_DOC_BYTES: u64 = 256 * 1024;

/// The size the docs-upkeep task (`maintain-docs`) keeps the two documents
/// within together, in the module's own tokens: every head carries both, so
/// each sentence they gain costs every session. The head itself renders the
/// documents whole, whatever their size up to [`MAX_PROJECT_DOC_BYTES`]
/// each; this is the task's bound, the 0.49 plugin's default.
pub const DOCS_BUDGET_TOKENS: u64 = 12_000;

/// The rendered `<project-docs>` block (empty when no readable doc) + the canonical
/// content hash (empty hash string when no readable doc).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectDocs {
    pub rendered_block: String,
    pub canonical_hash: String,
}

/// Canonicalize a doc body for stable hashing/rendering: strip a leading BOM, normalize
/// CRLF→LF, strip per-line trailing spaces/tabs, strip trailing blank lines.
fn canonicalize_doc_content(raw: &str) -> String {
    let no_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let lf = no_bom.replace("\r\n", "\n");
    let trimmed_lines: Vec<&str> = lf
        .split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect();
    let joined = trimmed_lines.join("\n");
    joined.trim_end_matches('\n').to_string()
}

fn escape_xml_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn escape_xml_content(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Read a doc safely: a regular file (NOT a symlink) within the size cap. Returns the
/// canonical content, or None if absent/unsafe/oversized.
///
/// Checking the path and then reading it is a race: the file can be swapped for a
/// symlink in between, and the read would follow it. The read handle must identify
/// the same file as the initial non-following check, so a
/// swap between the check and the open is refused, and a swap after the open no longer
/// matters. The read itself stops one byte past the
/// cap, so a file that grows after the check cannot pull an unbounded amount into m0.
fn read_safe_canonical(path: &Path) -> Option<String> {
    let file = open_checked_doc(path)?;
    let mut raw = Vec::new();
    file.take(MAX_PROJECT_DOC_BYTES + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() as u64 > MAX_PROJECT_DOC_BYTES {
        return None;
    }
    let raw = String::from_utf8(raw).ok()?;
    Some(canonicalize_doc_content(&raw))
}

#[cfg(not(windows))]
fn open_checked_doc(path: &Path) -> Option<fs::File> {
    // symlink_metadata does NOT follow a symlink (matches the TS lstat guard).
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_PROJECT_DOC_BYTES {
        return None;
    }
    #[cfg(any(test, feature = "test-support"))]
    test_support::BETWEEN_STAT_AND_OPEN.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(path);
        }
    });
    let file = fs::File::open(path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || !same_file(&meta, &opened) {
        return None;
    }
    Some(file)
}

#[cfg(windows)]
fn open_checked_doc(path: &Path) -> Option<fs::File> {
    use crate::windows_file::information;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };

    let mut options = fs::OpenOptions::new();
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let first = options.access_mode(FILE_READ_ATTRIBUTES).open(path).ok()?;
    let before = information(&first).ok()?;
    if !before.is_regular() || before.len > MAX_PROJECT_DOC_BYTES {
        return None;
    }
    #[cfg(any(test, feature = "test-support"))]
    test_support::BETWEEN_STAT_AND_OPEN.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(path);
        }
    });
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let opened = information(&file).ok()?;
    // Keep the first handle alive until the comparison so its file ID cannot be reused.
    let matches = opened.is_regular() && before.identity == opened.identity;
    drop(first);
    matches.then_some(file)
}

/// Whether two stats describe the same file.
#[cfg(unix)]
fn same_file(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.dev() == right.dev() && left.ino() == right.ino()
}

/// Whether two stats describe the same file. Without inode numbers in the standard
/// library, the type, length and modification time stand in for them.
#[cfg(not(any(unix, windows)))]
fn same_file(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.file_type() == right.file_type()
        && left.len() == right.len()
        && left.modified().ok() == right.modified().ok()
}

/// The modification time and size of each project document, `None` for one
/// that isn't there: enough to tell whether they changed without reading them.
pub type DocsState = [Option<(Option<std::time::SystemTime>, u64)>; 2];

pub fn docs_state(project_directory: &str) -> DocsState {
    PROJECT_DOC_FILES.map(|name| {
        let meta = fs::symlink_metadata(Path::new(project_directory).join(name)).ok()?;
        Some((meta.modified().ok(), meta.len()))
    })
}

/// Read, render and hash the project docs in `project_directory`. The caller
/// decides when to reread them; this function does not cache the render.
pub fn read_project_docs_canonical(project_directory: &str) -> ProjectDocs {
    let dir = Path::new(project_directory);
    let mut hash_pieces: Vec<String> = Vec::new();
    let mut rendered_sections: Vec<String> = Vec::new();

    for filename in PROJECT_DOC_FILES {
        let path = dir.join(filename);
        let Some(canonical) = read_safe_canonical(&path) else {
            continue;
        };
        hash_pieces.push(format!("file:{filename}\n{canonical}"));
        rendered_sections.push(format!(
            "<file name=\"{}\">\n{}\n</file>",
            escape_xml_attr(filename),
            escape_xml_content(&canonical)
        ));
    }

    let canonical_hash = if hash_pieces.is_empty() {
        String::new()
    } else {
        let mut hasher = Sha256::new();
        hasher.update(hash_pieces.join(PROJECT_DOCS_DELIMITER).as_bytes());
        format!("{:x}", hasher.finalize())
    };
    let rendered_block = if rendered_sections.is_empty() {
        String::new()
    } else {
        format!(
            "<project-docs>\n{}\n</project-docs>",
            rendered_sections.join("\n\n")
        )
    };

    ProjectDocs {
        rendered_block,
        canonical_hash,
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::{cell::RefCell, path::Path};

    type Hook = Box<dyn Fn(&Path)>;

    thread_local! {
        /// Runs between the non-following check and the read open, where a racing writer can act.
        pub(super) static BETWEEN_STAT_AND_OPEN: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub fn with_hook<T>(hook: impl Fn(&Path) + 'static, body: impl FnOnce() -> T) -> T {
        BETWEEN_STAT_AND_OPEN.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        let result = body();
        BETWEEN_STAT_AND_OPEN.with(|slot| *slot.borrow_mut() = None);
        result
    }
}

#[cfg(test)]
mod tests {
    /// A scratch folder removed when dropped.
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tempdir() -> TempDir {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ck-mc-docs-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    use super::{test_support::with_hook, *};
    use serde::Deserialize;
    use std::io::Write;

    /// A doc swapped for a symlink after it was checked must not be followed into the
    /// prompt.
    #[cfg(unix)]
    #[test]
    fn a_doc_swapped_for_a_symlink_after_the_check_is_skipped() {
        let dir = tempdir();
        let secret = dir.path().join("secret");
        fs::write(&secret, "PRIVATE KEY").unwrap();
        let project = dir.path().join("project");
        fs::create_dir_all(&project).unwrap();
        write_doc(&project, "ARCHITECTURE.md", "# Architecture\n");
        let docs = with_hook(
            move |path| {
                fs::remove_file(path).unwrap();
                std::os::unix::fs::symlink(&secret, path).unwrap();
            },
            || read_project_docs_canonical(project.to_str().unwrap()),
        );
        assert!(
            !docs.rendered_block.contains("PRIVATE KEY"),
            "{}",
            docs.rendered_block
        );
        assert_eq!(docs, ProjectDocs::default());
    }

    /// A doc that grows past the cap after it was checked is skipped, not read whole.
    #[test]
    fn a_doc_that_grows_past_the_cap_after_the_check_is_skipped() {
        let dir = tempdir();
        write_doc(dir.path(), "ARCHITECTURE.md", "# Architecture\n");
        let docs = with_hook(
            |path| {
                let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
                file.write_all(&vec![b'x'; MAX_PROJECT_DOC_BYTES as usize + 1])
                    .unwrap();
            },
            || read_project_docs_canonical(dir.path().to_str().unwrap()),
        );
        assert_eq!(docs, ProjectDocs::default());
    }

    fn write_doc(dir: &Path, name: &str, body: &str) {
        let mut f = fs::File::create(dir.join(name)).unwrap();
        f.write_all(body.as_bytes()).unwrap();
    }

    #[test]
    fn empty_when_no_docs() {
        let dir = tempdir();
        let docs = read_project_docs_canonical(dir.path().to_str().unwrap());
        assert_eq!(docs, ProjectDocs::default());
    }

    #[test]
    fn renders_and_hashes_both_docs() {
        let dir = tempdir();
        write_doc(dir.path(), "ARCHITECTURE.md", "# Arch\nbody");
        write_doc(dir.path(), "STRUCTURE.md", "# Struct\nlayout");
        let docs = read_project_docs_canonical(dir.path().to_str().unwrap());
        assert!(docs
            .rendered_block
            .starts_with("<project-docs>\n<file name=\"ARCHITECTURE.md\">"));
        assert!(docs.rendered_block.contains("<file name=\"STRUCTURE.md\">"));
        assert_eq!(docs.canonical_hash.len(), 64, "sha256 hex");
    }

    #[test]
    fn canonicalization_normalizes_bom_crlf_trailing() {
        let dir = tempdir();
        write_doc(
            dir.path(),
            "ARCHITECTURE.md",
            "\u{feff}line1  \r\nline2\t\n\n\n",
        );
        let docs = read_project_docs_canonical(dir.path().to_str().unwrap());
        assert!(
            docs.rendered_block.contains(">\nline1\nline2\n<"),
            "{}",
            docs.rendered_block
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_doc_is_skipped() {
        let dir = tempdir();
        let secret = dir.path().join("secret.txt");
        write_doc(dir.path(), "secret.txt", "TOP SECRET");
        std::os::unix::fs::symlink(&secret, dir.path().join("ARCHITECTURE.md")).unwrap();
        // a symlinked ARCHITECTURE.md must NOT be read (exfil guard); STRUCTURE.md still renders
        write_doc(dir.path(), "STRUCTURE.md", "real struct");
        let docs = read_project_docs_canonical(dir.path().to_str().unwrap());
        assert!(
            !docs.rendered_block.contains("TOP SECRET"),
            "symlink exfil blocked"
        );
        assert!(docs.rendered_block.contains("real struct"));
    }

    #[cfg(windows)]
    #[test]
    fn symlinked_doc_is_skipped_on_windows() {
        let dir = tempdir();
        let secret = dir.path().join("secret.txt");
        write_doc(dir.path(), "secret.txt", "TOP SECRET");
        if let Err(error) =
            std::os::windows::fs::symlink_file(&secret, dir.path().join("ARCHITECTURE.md"))
        {
            if error.raw_os_error() == Some(1314) {
                eprintln!("Windows symlink test could not create a symlink on this machine: required privilege is not held (1314)");
                return;
            }
            panic!("could not create document symlink: {error}");
        }
        write_doc(dir.path(), "STRUCTURE.md", "real struct");
        let docs = read_project_docs_canonical(dir.path().to_str().unwrap());
        assert!(
            !docs.rendered_block.contains("TOP SECRET"),
            "symlink exfil blocked"
        );
        assert!(docs.rendered_block.contains("real struct"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_rejects_a_doc_replaced_with_the_same_size_and_mtime() {
        let dir = tempdir();
        let doc = dir.path().join("ARCHITECTURE.md");
        let replacement = dir.path().join("replacement.md");
        fs::write(&doc, "original").unwrap();
        fs::write(&replacement, "replaced").unwrap();
        let time = filetime::FileTime::from_unix_time(1_700_000_000, 0);
        for path in [&doc, &replacement] {
            filetime::set_file_mtime(path, time).unwrap();
        }
        let before = doc.symlink_metadata().unwrap();
        let original = dir.path().join("original.md");
        let docs = with_hook(
            move |path| {
                fs::rename(path, &original).expect("rename the original after the first check");
                fs::rename(&replacement, path).expect("put the replacement in the original path");
                let after = path.symlink_metadata().unwrap();
                assert_eq!(before.file_type(), after.file_type());
                assert_eq!(before.len(), after.len());
                assert_eq!(before.modified().unwrap(), after.modified().unwrap());
            },
            || read_project_docs_canonical(dir.path().to_str().unwrap()),
        );
        assert_eq!(
            docs,
            ProjectDocs::default(),
            "a replacement with matching size and mtime is not the original document"
        );
    }

    #[test]
    fn oversized_doc_is_skipped() {
        let dir = tempdir();
        let big = "x".repeat((MAX_PROJECT_DOC_BYTES + 1) as usize);
        write_doc(dir.path(), "ARCHITECTURE.md", &big);
        write_doc(dir.path(), "STRUCTURE.md", "small");
        let docs = read_project_docs_canonical(dir.path().to_str().unwrap());
        assert!(!docs.rendered_block.contains(&big));
        assert!(docs.rendered_block.contains("small"));
    }

    // --- differential golden: the canonical hash + render must match the TS reference ---

    #[derive(Deserialize)]
    struct DocCase {
        files: Vec<(String, String)>, // (filename, raw body)
        rendered_block: String,
        canonical_hash: String,
    }
    #[derive(Deserialize)]
    struct DocsGolden {
        cases: Vec<DocCase>,
    }

    #[test]
    fn project_docs_golden_matches_reference() {
        let raw = include_str!("../../mc-module/testdata/project-docs-golden.json");
        let golden: DocsGolden = serde_json::from_str(raw).expect("parse project-docs-golden.json");
        assert!(!golden.cases.is_empty());
        for (n, case) in golden.cases.iter().enumerate() {
            let dir = tempdir();
            for (name, body) in &case.files {
                write_doc(dir.path(), name, body);
            }
            let docs = read_project_docs_canonical(dir.path().to_str().unwrap());
            assert_eq!(
                docs.rendered_block, case.rendered_block,
                "render mismatch case {n}"
            );
            assert_eq!(
                docs.canonical_hash, case.canonical_hash,
                "hash mismatch case {n}"
            );
        }
    }
}
