//! A project's checkout, as the code-reading dreamer tasks see it: the files
//! git tracks, the commit it is at, what changed since an earlier commit,
//! and a bounded literal search over the tracked files.
//!
//! A checkout is either a folder git works in, read with its uncommitted
//! changes, or a temporary copy of one commit of the repository
//! ([`Checkout::open_copy`]), read exactly as that commit holds it. In a
//! copy, git runs in the repository and every history and diff question ends
//! at the copied commit instead of a working tree.
//!
//! The verify tasks use it twice. Before a batch is sent, the module looks
//! up each path and code name a memory cites, so the model is told which
//! ones a plain search did not find. When a reply archives a memory because
//! everything it cites is gone, the module looks the name the reply gives up
//! again before anything is written, and asks git whether the checked-out
//! history ever held it: a name that was never here was not removed.
//!
//! Git runs with a timeout and a cap on what it prints, as the upkeep's
//! commit indexer runs it, and never with an external diff or text
//! conversion driver.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::branches::{read_blob, Copy, Refs};

/// How long one git command may run before it is killed.
pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Output past this many bytes is a failure, not a truncated answer.
const GIT_MAX_OUTPUT: usize = 64 * 1024 * 1024;
const RECENT_BRANCH_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Keep lists of commit IDs well below the Windows command-line limit. More
/// tips are searched in further calls, not left out.
const TIPS_PER_LOG: usize = 256;

pub(crate) struct RecentBranches {
    default: String,
    tips: Vec<String>,
    names: HashSet<String>,
}

/// How far one literal search may go before it stops and says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    pub max_files: usize,
    pub max_time: Duration,
}

/// The search the verify tasks run: far more files than a large repository
/// holds, and a few seconds, which reading every file of one takes.
pub(crate) const SEARCH_LIMITS: Limits = Limits {
    max_files: 50_000,
    max_time: Duration::from_secs(10),
};

/// What one literal search found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Search {
    /// For each name searched, in order, whether some tracked file holds it
    /// or some tracked path contains it.
    pub found: Vec<bool>,
    /// Tracked files read.
    pub files: usize,
    /// A limit stopped the search before every file was read, or a file
    /// could not be read. A name not found then may still be in the
    /// checkout, so nothing may be concluded from its absence.
    pub cut: bool,
    pub elapsed_ms: u64,
}

/// A project's checkout at the moment it was opened.
pub(crate) struct Checkout {
    /// The folder the files are read from, canonical, so a resolved file can
    /// be checked to be inside it.
    root: PathBuf,
    /// The folder git runs in: `root` itself, or for a copy the repository
    /// it was copied from.
    repo: PathBuf,
    /// For a copy, the commit it holds: history and diffs end there instead
    /// of at a working tree.
    at: Option<String>,
    /// For a copy, its folder, deleted when the checkout is dropped.
    _copy: Option<Copy>,
    /// Every path git tracks, relative to the root, with `/` separators.
    tracked: BTreeSet<String>,
    /// The names at the top of the checkout (see [`Checkout::top_level`]).
    top_level: BTreeSet<String>,
    head: Option<String>,
    committed_files: OnceLock<Result<BTreeSet<String>, String>>,
    /// Every tracked file and folder under each name it can be cited by,
    /// built on first use (see [`Checkout::has_path`]).
    cited_paths: OnceLock<HashSet<String>>,
}

impl Checkout {
    /// Read the checkout at `root`. Fails when the folder is missing or git
    /// can't list its tracked files.
    pub(crate) fn open(root: &Path) -> Result<Self, String> {
        let root = root
            .canonicalize()
            .map_err(|error| format!("the project folder {}: {error}", root.display()))?;
        let listed = run_git(&root, &["ls-files", "-z", "--cached"]).map_err(|error| {
            format!(
                "listing the files git tracks in {}: {error}",
                root.display()
            )
        })?;
        let head = run_git(&root, &["rev-parse", "HEAD"])
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| is_commit(text));
        Ok(Self::with(root.clone(), root, None, None, &listed, head))
    }

    /// A temporary copy of `commit` of the repository at `repo`, made with
    /// `git archive` so the repository itself is left as it was. The copy's
    /// folder is deleted when the checkout is dropped.
    pub(crate) fn open_copy(repo: &Path, commit: &str) -> Result<Self, String> {
        if !is_commit(commit) {
            return Err(format!("{commit} is not a commit id"));
        }
        let repo = repo
            .canonicalize()
            .map_err(|error| format!("the repository {}: {error}", repo.display()))?;
        let listed = run_git(
            &repo,
            &["ls-tree", "-r", "-z", "--name-only", "--full-tree", commit],
        )
        .map_err(|error| format!("listing the files of {commit}: {error}"))?;
        let copy = Copy::extract(&repo, commit)?;
        let root = copy
            .path()
            .canonicalize()
            .map_err(|error| format!("the copy of {commit}: {error}"))?;
        let mut checkout = Self::with(
            root,
            repo,
            Some(commit.to_owned()),
            Some(copy),
            &listed,
            Some(commit.to_owned()),
        );
        // A copy is read as its commit holds it; nothing in it is ignored.
        checkout.top_level.remove(".cortexkit");
        Ok(checkout)
    }

    fn with(
        root: PathBuf,
        repo: PathBuf,
        at: Option<String>,
        copy: Option<Copy>,
        listed: &str,
        head: Option<String>,
    ) -> Self {
        let tracked: BTreeSet<String> = listed
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect();
        // `.cortexkit` holds the project's local notes, which git may ignore
        // in part or in whole, and memories cite paths inside it.
        let top_level = tracked
            .iter()
            .filter_map(|path| path.split('/').next())
            .chain([".cortexkit"])
            .map(str::to_owned)
            .collect();
        Self {
            root,
            repo,
            at,
            _copy: copy,
            tracked,
            top_level,
            head,
            committed_files: OnceLock::new(),
            cited_paths: OnceLock::new(),
        }
    }

    /// The commit checked out when the checkout was opened, when there is
    /// one.
    pub(crate) fn head(&self) -> Option<&str> {
        self.head.as_deref()
    }

    /// The folder the checkout's files are read from: the working folder,
    /// or the copy's.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Whether the checkout is a temporary copy of one commit.
    #[cfg(test)]
    pub(crate) fn is_copy(&self) -> bool {
        self.at.is_some()
    }

    /// The files and folders at the top of the checkout: the first part of
    /// every tracked path, and `.cortexkit`.
    pub(crate) fn top_level(&self) -> &BTreeSet<String> {
        &self.top_level
    }

    /// `relative` as a tracked file path, when it names a tracked file that
    /// exists inside the checkout. A tracked symlink that leads outside it
    /// does not count.
    pub(crate) fn tracked_file(&self, relative: &str) -> Option<String> {
        let path = relative.trim().replace('\\', "/");
        let path = path.strip_prefix("./").unwrap_or(&path);
        if !self.tracked.contains(path) {
            return None;
        }
        let resolved = self.root.join(path).canonicalize().ok()?;
        (resolved.starts_with(&self.root) && resolved.is_file()).then(|| path.to_owned())
    }

    /// Whether `cited` names a tracked file or a folder holding tracked
    /// files. A path counts when it is the whole path from the root or its
    /// end, cut at a `/`: memories often cite `dreamer/task.rs` for
    /// `crates/mc-module/src/dreamer/task.rs`. `None` when `cited` holds no
    /// path at all.
    pub(crate) fn has_path(&self, cited: &str) -> Option<bool> {
        let path = clean_path(cited)?;
        if is_glob(&path) {
            return self.committed_has_path(cited).ok();
        }
        let known = self.cited_paths.get_or_init(|| {
            let mut known = HashSet::new();
            for file in &self.tracked {
                let parts: Vec<&str> = file.split('/').collect();
                // Every tail of the file's path, and every tail of each
                // folder above it.
                for end in 1..=parts.len() {
                    for start in 0..end {
                        known.insert(parts[start..end].join("/"));
                    }
                }
            }
            known
        });
        Some(known.contains(&path))
    }

    /// Compare the checked commit to an empty tree so Git matches the same
    /// pathspec against all tracked paths, including files with no content.
    pub(crate) fn committed_has_path(&self, cited: &str) -> Result<bool, String> {
        let head = self.head().ok_or("the checkout has no commit")?;
        let [itself, inside] = history_pathspec(cited)?;
        let empty = run_git(&self.repo, &["hash-object", "-t", "tree", "--stdin"])?;
        let output = run_git_output(
            &self.repo,
            &[
                "diff-tree",
                "--quiet",
                "--no-renames",
                "-r",
                empty.trim(),
                head,
                "--",
                &itself,
                &inside,
            ],
            GIT_TIMEOUT,
        )?;
        match output.code {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(format!("git diff-tree: {}", output.stderr.trim())),
        }
    }

    /// Search whole blobs at the checked commit, not the worktree or index.
    pub(crate) fn committed_has_text(&self, text: &str) -> Result<bool, String> {
        let head = self.head().ok_or("the checkout has no commit")?;
        let output = run_git_output(
            &self.repo,
            &[
                "grep",
                "--quiet",
                "--fixed-strings",
                "--no-textconv",
                "-e",
                text,
                head,
                "--",
            ],
            GIT_TIMEOUT,
        )?;
        match output.code {
            Some(0) => Ok(true),
            Some(1) if output.stderr.is_empty() => Ok(false),
            _ => Err(format!("git grep: {}", output.stderr.trim())),
        }
    }

    /// Whether some commit of the checked-out history touched a file at the
    /// path `cited` or under it, the path matched whole or by its end as
    /// [`Checkout::has_path`] matches it. `Err` when `cited` holds no path,
    /// or git fails or runs longer than `timeout`.
    pub(crate) fn path_in_history(&self, cited: &str, timeout: Duration) -> Result<bool, String> {
        let [itself, inside] = history_pathspec(cited)?;
        let mut args = vec!["log", "--format=%H", "-1"];
        args.push(self.head().ok_or("the checkout has no commit")?);
        args.extend(["--", itself.as_str(), inside.as_str()]);
        run_git_within(&self.repo, &args, timeout).map(|listed| names_a_commit(&listed))
    }

    /// Whether some commit of the checked-out history added or removed
    /// `text` as literal text in a file (git's pickaxe, `git log -S`).
    /// `Err` when git fails or runs longer than `timeout`.
    pub(crate) fn text_in_history(&self, text: &str, timeout: Duration) -> Result<bool, String> {
        self.text_in_file_history(text, None, timeout)
    }

    pub(crate) fn text_in_file_history(
        &self,
        text: &str,
        file: Option<&str>,
        timeout: Duration,
    ) -> Result<bool, String> {
        let pickaxe = format!("-S{text}");
        let mut args = vec![
            "log",
            pickaxe.as_str(),
            "--no-ext-diff",
            "--no-textconv",
            "--format=%H",
            "-1",
        ];
        args.push(self.head().ok_or("the checkout has no commit")?);
        let pathspec = file.map(|path| format!(":(top,literal){path}"));
        args.push("--");
        args.extend(pathspec.as_deref());
        run_git_within(&self.repo, &args, timeout).map(|listed| names_a_commit(&listed))
    }

    /// The default branch and all recent local tips not reachable from it.
    pub(crate) fn recent_unmerged_branches(&self) -> Result<RecentBranches, String> {
        let (_, default) = Refs::read(&self.repo)?
            .default_branch()
            .ok_or("the default branch could not be resolved")?;
        let unmerged = format!("--no-merged={default}");
        let listed = run_git_within(
            &self.repo,
            &[
                "for-each-ref",
                &unmerged,
                "--sort=-committerdate",
                "--format=%(refname)%09%(objectname)%09%(committerdate:unix)",
                "refs/heads/",
            ],
            GIT_TIMEOUT,
        )
        .map_err(|why| {
            format!("listing local branches not merged into the default branch failed: {why}")
        })?;
        let cutoff = crate::memory_writes::now_ms() / 1000 - RECENT_BRANCH_AGE.as_secs() as i64;
        let mut tips = Vec::new();
        let mut names = HashSet::new();
        let mut seen = HashSet::new();
        for line in listed.lines() {
            let mut fields = line.split('\t');
            let name = fields
                .next()
                .and_then(|field| field.strip_prefix("refs/heads/"));
            let commit = fields.next().filter(|field| is_commit(field));
            let date = fields.next().and_then(|field| field.parse::<i64>().ok());
            let (Some(name), Some(commit), Some(date), None) = (name, commit, date, fields.next())
            else {
                return Err("git did not report a name, commit and date for a local branch".into());
            };
            if date < cutoff {
                break;
            }
            names.insert(name.to_owned());
            if seen.insert(commit) {
                tips.push(commit.to_owned());
            }
        }
        Ok(RecentBranches {
            default,
            tips,
            names,
        })
    }

    /// A commit in the recent tips' unmerged history that touched `cited`.
    pub(crate) fn path_in_unmerged_history(
        &self,
        branches: &RecentBranches,
        cited: &str,
        timeout: Duration,
    ) -> Result<Option<String>, String> {
        let [itself, inside] = history_pathspec(cited)?;
        self.unmerged_change(branches, &[], &[&itself, &inside], timeout)
    }

    /// A commit in the recent tips' unmerged history that changed how often
    /// a file contains `text` literally (git's pickaxe).
    pub(crate) fn text_in_unmerged_history(
        &self,
        branches: &RecentBranches,
        text: &str,
        timeout: Duration,
    ) -> Result<Option<String>, String> {
        let pickaxe = format!("-S{text}");
        self.unmerged_change(
            branches,
            &[&pickaxe, "--no-ext-diff", "--no-textconv"],
            &[],
            timeout,
        )
    }

    fn unmerged_change(
        &self,
        branches: &RecentBranches,
        filters: &[&str],
        paths: &[&str],
        timeout: Duration,
    ) -> Result<Option<String>, String> {
        let started = Instant::now();
        for tips in branches.tips.chunks(TIPS_PER_LOG) {
            let mut args = vec!["log", "--format=%H", "-1"];
            args.extend_from_slice(filters);
            args.extend(tips.iter().map(String::as_str));
            args.extend(["--not", &branches.default, "--"]);
            args.extend_from_slice(paths);
            let found =
                run_git_within(&self.repo, &args, timeout.saturating_sub(started.elapsed()))?;
            let commit = found.trim();
            if is_commit(commit) {
                return Ok(Some(commit.to_owned()));
            }
            if !commit.is_empty() {
                return Err("git log did not report a commit id".into());
            }
        }
        Ok(None)
    }

    /// A recent branch containing `commit`, when git can still name one.
    pub(crate) fn branch_containing(
        &self,
        branches: &RecentBranches,
        commit: &str,
    ) -> Option<String> {
        let contains = format!("--contains={commit}");
        let listed = run_git_within(
            &self.repo,
            &[
                "for-each-ref",
                &contains,
                "--format=%(refname)",
                "refs/heads/",
            ],
            GIT_TIMEOUT,
        )
        .ok()?;
        // Filter before taking the first match: stale branches can contain
        // the commit too.
        listed
            .lines()
            .filter_map(|name| name.strip_prefix("refs/heads/"))
            .find(|name| branches.names.contains(*name))
            .map(str::to_owned)
    }

    /// Look for each of `names` as literal bytes in the tracked paths and in
    /// every tracked file, stopping once all are found or a limit is
    /// reached. A name shorter than four bytes always counts as found: it is
    /// too short to say anything by its absence.
    pub(crate) fn search(&self, names: &[&str], limits: &Limits) -> Search {
        let started = Instant::now();
        let mut matcher = Matcher::new(names);
        let mut cut = false;
        let mut files = 0;
        let paths: String = self
            .tracked
            .iter()
            .map(|path| format!("{path}\n"))
            .collect();
        matcher.scan(paths.as_bytes());
        for path in &self.tracked {
            if matcher.remaining == 0 {
                break;
            }
            if files >= limits.max_files || started.elapsed() >= limits.max_time {
                cut = true;
                break;
            }
            files += 1;
            let full = self.root.join(path);
            // A tracked symlink may lead outside the checkout, and a
            // submodule is a folder: neither is read.
            match std::fs::symlink_metadata(&full) {
                Ok(metadata) if metadata.is_file() => {}
                Ok(_) => continue,
                // Deleted from the working tree but still in the index.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    cut = true;
                    continue;
                }
            }
            match std::fs::read(&full) {
                Ok(bytes) => matcher.scan(&bytes),
                Err(_) => cut = true,
            }
        }
        Search {
            found: matcher.found,
            files,
            cut,
            elapsed_ms: started.elapsed().as_millis() as u64,
        }
    }

    /// The tracked files that differ between `commit` and the working tree,
    /// uncommitted changes included, or for a copy its commit. `None` when
    /// git can't tell, for example because the commit is gone.
    pub(crate) fn changed_since(&self, commit: &str) -> Option<BTreeSet<String>> {
        if !is_commit(commit) {
            return None;
        }
        let mut args = vec!["diff", "--name-only", "--no-renames", "-z", commit];
        args.extend(self.at.as_deref());
        args.push("--");
        let listed = run_git(&self.repo, &args).ok()?;
        Some(
            listed
                .split('\0')
                .filter(|path| !path.is_empty())
                .map(str::to_owned)
                .collect(),
        )
    }

    /// The tracked files with uncommitted changes; none in a copy.
    pub(crate) fn uncommitted(&self) -> Option<BTreeSet<String>> {
        if self.at.is_some() {
            return Some(BTreeSet::new());
        }
        self.changed_since(self.head()?)
    }

    /// When the last commit touching `file` was made, in milliseconds.
    pub(crate) fn last_commit_ms(&self, file: &str) -> Option<i64> {
        let mut args = vec!["log", "-1", "--format=%ct"];
        args.extend(self.at.as_deref());
        args.extend(["--", file]);
        run_git(&self.repo, &args)
            .ok()?
            .trim()
            .parse::<i64>()
            .ok()
            .map(|seconds| seconds.saturating_mul(1_000))
    }

    /// `file`'s changes from `base` to the working tree, or for a copy to its
    /// commit, as a unified diff.
    pub(crate) fn diff(&self, base: &str, file: &str) -> Option<String> {
        if !is_commit(base) {
            return None;
        }
        let mut args = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color", base];
        args.extend(self.at.as_deref());
        args.extend(["--", file]);
        run_git(&self.repo, &args).ok()
    }

    /// The file `cited` names as the checkout's commit holds it, with its
    /// path from the top: the tracked file at that path, or else the one
    /// tracked file whose path ends with it. A path inside the checkout's
    /// folder may be written in full. `Ok(None)` when the commit holds no such
    /// file; `Err` when the checkout has no commit or git fails. Uncommitted
    /// changes are not read: the commit is what a confirmation records.
    pub(crate) fn committed(&self, cited: &str) -> Result<Option<(String, String)>, String> {
        let head = self.head().ok_or("the checkout has no commit")?;
        let inside = format!("{}/", self.root.display());
        let cited = cited.trim();
        let Some(path) = clean_path(cited.strip_prefix(inside.as_str()).unwrap_or(cited)) else {
            return Ok(None);
        };
        // For a live checkout the index can differ from the checked commit.
        // It cannot disambiguate a relative citation to a committed file.
        let files = if self.at.is_some() {
            &self.tracked
        } else {
            self.committed_files
                .get_or_init(|| {
                    run_git(
                        &self.repo,
                        &["ls-tree", "-r", "-z", "--name-only", "--full-tree", head],
                    )
                    .map(|files| {
                        files
                            .split('\0')
                            .filter(|path| !path.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                })
                .as_ref()
                .map_err(Clone::clone)?
        };
        let path = if files.contains(&path) {
            path
        } else {
            let end = format!("/{path}");
            let mut ending = files.iter().filter(|file| file.ends_with(&end));
            match (ending.next(), ending.next()) {
                (Some(only), None) => only.clone(),
                _ => return Ok(None),
            }
        };
        let pathspec = format!(":(top,literal){path}");
        let listed = run_git(
            &self.repo,
            &["ls-tree", "-z", "--full-tree", head, "--", &pathspec],
        )?;
        // `<mode> blob <object>\t<path>`
        let object = listed.split('\0').find_map(|entry| {
            let (fields, listed_path) = entry.split_once('\t')?;
            let fields: Vec<&str> = fields.split(' ').collect();
            (listed_path == path && fields.get(1) == Some(&"blob"))
                .then(|| fields.get(2).map(|object| (*object).to_owned()))
                .flatten()
        });
        let Some(object) = object else {
            return Ok(None);
        };
        Ok(Some((path, read_blob(&self.repo, &object)?)))
    }
}

/// `cited` as a path relative to some folder: `/` separators, without a
/// leading `./`, a trailing `/`, or a line reference (`:12`, `#L12`).
/// `None` when nothing is left, or when it starts at the filesystem's root
/// or the home folder, which a checkout's paths never do.
pub(crate) fn clean_path(cited: &str) -> Option<String> {
    let mut path = cited.trim().replace('\\', "/");
    if path.starts_with('/') || path.starts_with('~') || path.contains("://") {
        return None;
    }
    if let Some(at) = path.find("#L") {
        path.truncate(at);
    }
    // `file.rs:12` or `file.rs:12:4`.
    while let Some((head, tail)) = path.rsplit_once(':') {
        if tail.is_empty() || !tail.bytes().all(|byte| byte.is_ascii_digit()) {
            break;
        }
        path = head.to_owned();
    }
    while let Some(rest) = path.strip_prefix("./") {
        path = rest.to_owned();
    }
    let path = path.trim_end_matches('/').to_owned();
    (!path.is_empty() && !path.split('/').any(|part| part.is_empty() || part == ".."))
        .then_some(path)
}

/// Match the path itself or files in the named folder at any depth.
fn history_pathspec(cited: &str) -> Result<[String; 2], String> {
    let path = clean_path(cited).ok_or_else(|| format!("{cited} is not a path"))?;
    Ok([format!(":(glob)**/{path}"), format!(":(glob)**/{path}/**")])
}

fn is_glob(path: &str) -> bool {
    path.contains(['*', '?', '['])
}

pub(crate) fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether `git log --format=%H` printed a commit id.
fn names_a_commit(listed: &str) -> bool {
    listed.lines().any(|line| {
        let line = line.trim();
        !line.is_empty() && line.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

/// Finds which of many names occur in a text, each at most once. Every
/// position of the text is compared with the names that start with the same
/// four bytes, so names that overlap each other in the text are all found.
struct Matcher<'a> {
    names: Vec<&'a [u8]>,
    /// The names by their first four bytes.
    by_prefix: HashMap<u32, Vec<usize>>,
    /// One bit for each pair of first two bytes some name starts with, so
    /// most positions are passed over without a map lookup.
    pairs: Vec<u64>,
    found: Vec<bool>,
    remaining: usize,
}

impl<'a> Matcher<'a> {
    fn new(names: &[&'a str]) -> Self {
        let mut matcher = Self {
            names: names.iter().map(|name| name.as_bytes()).collect(),
            by_prefix: HashMap::new(),
            pairs: vec![0; 1024],
            found: vec![false; names.len()],
            remaining: 0,
        };
        for (index, name) in matcher.names.iter().enumerate() {
            if name.len() < 4 {
                matcher.found[index] = true;
                continue;
            }
            matcher
                .by_prefix
                .entry(u32::from_le_bytes([name[0], name[1], name[2], name[3]]))
                .or_default()
                .push(index);
            let pair = usize::from(name[0]) | (usize::from(name[1]) << 8);
            matcher.pairs[pair >> 6] |= 1 << (pair & 63);
            matcher.remaining += 1;
        }
        matcher
    }

    fn scan(&mut self, text: &[u8]) {
        if self.remaining == 0 || text.len() < 4 {
            return;
        }
        for at in 0..=text.len() - 4 {
            let pair = usize::from(text[at]) | (usize::from(text[at + 1]) << 8);
            if self.pairs[pair >> 6] & (1 << (pair & 63)) == 0 {
                continue;
            }
            let key = u32::from_le_bytes([text[at], text[at + 1], text[at + 2], text[at + 3]]);
            let Some(candidates) = self.by_prefix.get(&key) else {
                continue;
            };
            for &index in candidates {
                if !self.found[index] && text[at..].starts_with(self.names[index]) {
                    self.found[index] = true;
                    self.remaining -= 1;
                    if self.remaining == 0 {
                        return;
                    }
                }
            }
        }
    }
}

/// Run git in `root` and return what it prints, or why it failed, killing
/// it after [`GIT_TIMEOUT`].
fn run_git(root: &Path, args: &[&str]) -> Result<String, String> {
    run_git_within(root, args, GIT_TIMEOUT)
}

/// [`run_git`], killing git after `timeout`.
pub(crate) fn run_git_within(
    root: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<String, String> {
    let output = run_git_output(root, args, timeout)?;
    if output.code != Some(0) {
        return Err(output.stderr.trim().chars().take(500).collect());
    }
    Ok(output.stdout)
}

/// What a git command that ran to its end printed, and how it exited.
pub(crate) struct GitOutput {
    /// Its exit code; `None` when a signal ended it.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Run git in `root`, killing it after `timeout`. `Err` when it can't be
/// started, runs past `timeout` or prints more than [`GIT_MAX_OUTPUT`];
/// otherwise what it printed and its exit code, whatever that is, for a
/// command whose exit code is its answer (`git grep -q`).
pub(crate) fn run_git_output(
    root: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<GitOutput, String> {
    let output = run_git_raw_output(root, args, timeout)?;
    Ok(GitOutput {
        code: output.code,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: output.stderr,
    })
}

/// A successful git command's stdout without decoding paths as UTF-8.
pub(crate) fn run_git_bytes(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = run_git_raw_output(root, args, GIT_TIMEOUT)?;
    if output.code != Some(0) {
        return Err(output.stderr.trim().chars().take(500).collect());
    }
    Ok(output.stdout)
}

/// Read a child's pipe to its end, so the child can always finish, but keep
/// only its first `max` bytes and one more, which shows the caller that there
/// was more. An answer over the limit is refused, and holding all of it until
/// then would cost as much memory as the child cares to print.
pub(crate) fn keep_output(pipe: &mut impl Read, max: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let _ = pipe.by_ref().take(max as u64 + 1).read_to_end(&mut kept);
    let _ = std::io::copy(pipe, &mut std::io::sink());
    kept
}

struct RawGitOutput {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
}

fn run_git_raw_output(
    root: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<RawGitOutput, String> {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(root)
        // A read must not take git's index lock, which a person's own git
        // command in the same checkout would then find held.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        // No console window flashes on Windows (CREATE_NO_WINDOW).
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().map_err(|error| format!("git: {error}"))?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    // Both pipes are drained while git runs, so a long answer can't block it.
    // A reader that cannot protect its thread drops its pipe unread, and the
    // run fails below.
    let out = std::thread::spawn(move || {
        crate::thread_protection::protect_current_thread()?;
        Ok::<_, std::io::Error>(keep_output(&mut stdout, GIT_MAX_OUTPUT))
    });
    let err = std::thread::spawn(move || {
        crate::thread_protection::protect_current_thread()?;
        Ok::<_, std::io::Error>(keep_output(&mut stderr, GIT_MAX_OUTPUT))
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            // An answer seen only after the deadline came too late: a
            // lookup that ran past its time tells nothing, however fast git
            // was (a zero timeout always times out).
            Ok(Some(status)) if Instant::now() <= deadline => break Some(status),
            Ok(Some(_)) => break None,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Err(error) => return Err(format!("git: {error}")),
        }
    };
    // A reader that panicked counts as one that read nothing.
    let stdout = out.join().unwrap_or_else(|_| Ok(Vec::new()));
    let stderr = err.join().unwrap_or_else(|_| Ok(Vec::new()));
    let (stdout, stderr) = match (stdout, stderr) {
        (Ok(stdout), Ok(stderr)) => (stdout, String::from_utf8_lossy(&stderr).into_owned()),
        (Err(error), _) | (_, Err(error)) => return Err(format!("git: {error}")),
    };
    match status {
        None => Err(format!("git {} timed out", args.first().unwrap_or(&""))),
        Some(_) if stdout.len() > GIT_MAX_OUTPUT => Err(format!(
            "git {} printed too much",
            args.first().unwrap_or(&"")
        )),
        Some(status) => Ok(RawGitOutput {
            code: status.code(),
            stdout,
            stderr,
        }),
    }
}

#[cfg(test)]
#[path = "checkout_tests.rs"]
pub(crate) mod tests;
