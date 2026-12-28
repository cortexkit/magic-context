//! Live branch tips and the worktrees the keeper can show.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::dreamer::branches::{LiveBranch, Refs};
use crate::dreamer::git_path::git_compatible;

/// A shown line. The session can store this record without storing the cache.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    pub name: String,
    pub worktree: PathBuf,
    pub commit: String,
}

pub struct Lines {
    /// Live lines with or without a checkout, in the order `Refs` folded them.
    pub(crate) live: Vec<LiveBranch>,
    pub shown: Vec<Line>,
}

impl Lines {
    #[cfg(feature = "test-support")]
    pub fn from_shown_for_test(shown: Vec<Line>) -> Self {
        Self {
            live: Vec::new(),
            shown,
        }
    }

    pub fn discover(project: &Path, branches: &[String]) -> Result<Self, String> {
        let project = git_compatible(project);
        let refs = Refs::read(&project)?;
        let live = refs.lines(&project, branches)?;
        let mut shown: Vec<Line> = Vec::new();
        for (index, line) in live.iter().enumerate() {
            if !relative(Path::new(&line.name))
                || live[..index]
                    .iter()
                    .any(|first| collides(&first.name, &line.name))
            {
                continue;
            }
            if let Some(worktree) = refs.worktree_at_tip(line) {
                shown.push(Line {
                    name: line.name.clone(),
                    worktree: worktree.to_owned(),
                    commit: line.commit.clone(),
                });
            }
        }
        Ok(Self { live, shown })
    }
}

/// No two lines can use one cache directory, or put one line inside another.
pub(super) fn collides(first: &str, later: &str) -> bool {
    let first = first.to_lowercase();
    let later = later.to_lowercase();
    first == later
        || first
            .strip_prefix(&later)
            .is_some_and(|rest| rest.starts_with('/'))
        || later
            .strip_prefix(&first)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub(super) fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|part| {
            let Component::Normal(name) = part else {
                return false;
            };
            // A colon can select an alternate data stream on Windows.
            !cfg!(windows) || !name.to_string_lossy().contains(':')
        })
}

/// Keep slash-bearing line names intact. The optional location describes
/// evidence for the model; the watcher always operates on the whole file.
pub(super) fn split_ref<'a, 'r>(
    shown: &'a [Line],
    reference: &'r str,
) -> Option<(&'a Line, &'r Path)> {
    let (line, file) = shown.iter().find_map(|line| {
        let file = reference.strip_prefix(&line.name)?.strip_prefix('/')?;
        Some((line, file))
    })?;
    let file = match file.rsplit_once(':') {
        Some((path, suffix)) if line_location(suffix) => path,
        _ => file,
    };
    let path = Path::new(file);
    (relative(path) && !file.split('/').any(|part| matches!(part, "" | "." | "..")))
        .then_some((line, path))
}

fn line_location(suffix: &str) -> bool {
    let decimal = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    match suffix.split_once('-') {
        Some((first, last)) => decimal(first) && decimal(last),
        None => decimal(suffix),
    }
}
