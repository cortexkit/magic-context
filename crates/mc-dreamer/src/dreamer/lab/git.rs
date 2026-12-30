//! Git reads use committed objects, literal paths and a fixed argv grammar.

use std::path::{Component, Path};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::Deserialize;

use crate::dreamer::git_path::{canonicalize_for_git, git_compatible};

const MAX_OUTPUT: usize = 32 * 1024;
/// Tests run hundreds at a time, and on macOS the first git of a machine first
/// looks for the developer tools, so they get longer than a reviewer does.
const TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 120 } else { 10 });
/// The most commits one `log` shows, as its fixed `--max-count` says too.
const MAX_COMMITS: usize = 40;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub checkout: Option<String>,
    command: String,
    #[serde(default)]
    refs: Vec<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    options: Vec<String>,
}

impl Request {
    pub(crate) async fn read(self, root: &Path) -> Result<String, String> {
        let args = self.arguments(root).await?;
        git(root, &args).await
    }

    pub(crate) async fn read_excluding(
        self,
        root: &Path,
        excluded: &[String],
    ) -> Result<String, String> {
        if excluded.is_empty() {
            return self.read(root).await;
        }
        let is_excluded = |path: &str| {
            excluded
                .iter()
                .any(|entry| Path::new(path).starts_with(entry))
        };
        // Validate the literal paths and the command before adding any pathspecs
        // of our own. Blame takes a single literal file, not a pathspec list.
        let mut args = self.arguments(root).await?;
        if self.paths.iter().any(|path| is_excluded(path)) {
            return Err("git_read cannot open an excluded bench path".into());
        }
        if self.command != "blame" {
            let first_path = args.len() - self.paths.len();
            for path in &mut args[first_path..] {
                *path = format!(":(top,literal){path}");
            }
            args.extend(
                excluded
                    .iter()
                    .map(|path| format!(":(top,literal,exclude){path}")),
            );
            if self.command != "ls-files" {
                args.insert(1, "--no-renames".into());
            }
            args.insert(0, "--no-literal-pathspecs".into());
        }
        git(root, &args).await
    }

    async fn arguments(&self, root: &Path) -> Result<Vec<String>, String> {
        let spec = COMMANDS
            .iter()
            .find(|spec| spec.name == self.command)
            .ok_or_else(|| format!("git_read does not allow the {:?} subcommand", self.command))?;
        let (mut options, mut refs) = (self.options.clone(), self.refs.clone());
        let count = match spec.name {
            "log" => {
                let in_refs = take_count(&mut refs);
                take_count(&mut options).or(in_refs)
            }
            "show" => take_count(&mut options),
            _ => None,
        };
        if !spec.refs.contains(&refs.len()) {
            return Err(format!("git {} expects {:?} refs", self.command, spec.refs));
        }
        if let Some(option) = options
            .iter()
            .find(|option| !spec.options.contains(&option.as_str()))
        {
            return Err(format!(
                "git {} does not allow option {option:?}; {}",
                self.command,
                spec.allowed()
            ));
        }
        if spec.name == "show" && count.is_some_and(|count| count != 1) {
            return Err("git show reads one commit; use log with a count for several".into());
        }
        if self.paths.len() > 16 || (self.command == "blame" && self.paths.len() != 1) {
            return Err("git_read takes at most 16 paths (blame requires exactly one)".into());
        }
        for path in &self.paths {
            validate_path(root, path)?;
        }
        let mut args = vec![spec.name.to_owned()];
        args.extend(spec.fixed.iter().map(|value| (*value).to_owned()));
        if let Some(count) = count.filter(|_| spec.name == "log") {
            // Git takes the last count it is given, so this one replaces the
            // fixed count and must respect the same limit.
            args.push(format!("--max-count={}", count.min(MAX_COMMITS)));
        }
        args.extend(options);
        if refs.is_empty() && self.command != "ls-files" {
            refs.push("HEAD".into());
        }
        for reference in &refs {
            args.push(resolve_commit(root, reference).await?);
        }
        args.push("--".into());
        args.extend(self.paths.iter().cloned());
        Ok(args)
    }
}

struct CommandSpec {
    name: &'static str,
    refs: std::ops::RangeInclusive<usize>,
    options: &'static [&'static str],
    fixed: &'static [&'static str],
}

impl CommandSpec {
    fn allowed(&self) -> String {
        if self.options.is_empty() {
            return "it takes no options".into();
        }
        let count = if self.name == "log" {
            format!(", and a count such as -3 (at most {MAX_COMMITS})")
        } else {
            String::new()
        };
        format!("allowed: {}{count}", self.options.join(", "))
    }
}

/// Removes every commit count from `entries` and returns the last one, which
/// is the one Git would use. Git writes a count of 3 as `-3`, `-n3`,
/// `--max-count=3`, or `-n` followed by `3`; the last form may arrive as one
/// entry or as two. A count of 0 is left in place, to be refused.
fn take_count(entries: &mut Vec<String>) -> Option<usize> {
    let number = |text: &str| {
        let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        // More digits than fit in a usize still mean "as many as allowed".
        digits
            .then(|| text.parse().unwrap_or(usize::MAX))
            .filter(|count| *count != 0)
    };
    let mut last = None;
    let mut index = 0;
    while let Some(entry) = entries.get(index) {
        let (count, used) = if entry == "-n" {
            (entries.get(index + 1).and_then(|next| number(next)), 2)
        } else {
            let digits = entry
                .strip_prefix("--max-count=")
                .or_else(|| entry.strip_prefix("-n").map(str::trim_start))
                .or_else(|| entry.strip_prefix('-'));
            (digits.and_then(number), 1)
        };
        if count.is_some() {
            last = count;
            entries.drain(index..index + used);
        } else {
            index += 1;
        }
    }
    last
}

// Admission and execution use the same table. Git's defaults are not safe:
// `blame` otherwise honors checkout-configured text conversion, for example.
// Optional flags shape output only; none can undo a fixed safety flag.
const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "log",
        refs: 0..=1,
        options: &["--oneline", "--stat", "-p", "--name-only", "--name-status"],
        fixed: &[
            "--max-count=40",
            "--no-ext-diff",
            "--no-textconv",
            "--no-show-signature",
        ],
    },
    CommandSpec {
        name: "show",
        refs: 0..=1,
        options: &["--oneline", "--stat", "-p", "--name-only", "--name-status"],
        fixed: &["--no-ext-diff", "--no-textconv", "--no-show-signature"],
    },
    CommandSpec {
        name: "diff",
        refs: 2..=2,
        options: &["--stat", "-p", "--name-only", "--name-status"],
        fixed: &["--no-ext-diff", "--no-textconv", "--ignore-submodules=all"],
    },
    CommandSpec {
        name: "blame",
        refs: 0..=1,
        options: &[],
        fixed: &["--no-textconv"],
    },
    CommandSpec {
        name: "ls-files",
        refs: 0..=0,
        options: &[],
        fixed: &["--cached"],
    },
];

pub(super) fn commands() -> impl Iterator<Item = &'static str> {
    COMMANDS.iter().map(|spec| spec.name)
}

pub(super) fn options() -> std::collections::BTreeSet<&'static str> {
    COMMANDS
        .iter()
        .flat_map(|spec| spec.options.iter().copied())
        .collect()
}

/// What one entry of `options` looks like: a flag, a commit count in any
/// spelling, or the number after a separate `-n`.
pub(super) fn option_pattern() -> String {
    let flags = options().into_iter().collect::<Vec<_>>().join("|");
    format!("^({flags}|-n|(-|-n ?|--max-count=)?[0-9]+)$")
}

fn validate_path(root: &Path, path: &str) -> Result<(), String> {
    let refused = || format!("git_read path {path:?} must stay inside the checkout");
    if path.is_empty() || path.len() > 4096 || path.contains(['\\', ':', '\0']) {
        return Err(refused());
    }
    let real_root = root.canonicalize().map_err(|_| refused())?;
    let mut inside = root.to_owned();
    for part in Path::new(path).components() {
        let Component::Normal(part) = part else {
            return Err(refused());
        };
        if part.eq_ignore_ascii_case(".git") {
            return Err(refused());
        }
        inside.push(part);
        // Historical files may no longer exist. Check each existing ancestor
        // including dangling links, which canonicalize alone would miss.
        match inside.symlink_metadata() {
            Ok(metadata) if metadata.file_type().is_symlink() => return Err(refused()),
            Ok(_) => {
                if !inside
                    .canonicalize()
                    .is_ok_and(|real| real.starts_with(&real_root))
                {
                    return Err(refused());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{}: {error}", inside.display())),
        }
    }
    Ok(())
}

async fn resolve_commit(root: &Path, reference: &str) -> Result<String, String> {
    // No reflog selectors, ranges, revision:path, URL, or absolute/parent
    // paths. Resolve one local commit and use only its object id downstream.
    if reference.is_empty()
        || reference.len() > 256
        || reference.starts_with(['-', '/'])
        || reference.contains("..")
        || !reference
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_./-~^".contains(&byte))
    {
        return Err(format!(
            "git_read ref {reference:?} is not a local commit ref"
        ));
    }
    let commit = git(
        root,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
    )
    .await?;
    let commit = commit.trim();
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "git did not resolve {reference:?} to one commit id"
        ));
    }
    Ok(commit.into())
}

pub(super) async fn check_worktree(root: &Path) -> Result<(), String> {
    let top = git(root, &["rev-parse", "--show-toplevel"]).await?;
    let top = Path::new(top.trim_end_matches(['\r', '\n']));
    if canonicalize_for_git(top).as_deref().ok() != Some(git_compatible(root).as_ref()) {
        return Err(format!(
            "{} is not the root of a git worktree",
            root.display()
        ));
    }
    Ok(())
}

pub(crate) async fn check_pin(
    root: &Path,
    commit: &str,
    excluded: &[String],
) -> Result<(), String> {
    check_worktree(root).await?;
    if git(root, &["rev-parse", "--verify", "HEAD^{commit}"])
        .await?
        .trim()
        != commit
    {
        return Err(format!(
            "{} is not at pinned commit {commit}",
            root.display()
        ));
    }
    for path in excluded {
        validate_path(root, path)?;
        if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
            return Err(format!(
                "excluded bench path {path:?} must be a literal relative path"
            ));
        }
        match root.join(path).symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => {
                return Err(format!(
                    "excluded bench path {path:?} is accessible or could not be checked under {}",
                    root.display()
                ))
            }
        }
    }
    let status = git(
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignored=matching",
            "--ignore-submodules=none",
        ],
    )
    .await?;
    for change in status.split_terminator('\0') {
        let deleted = change
            .strip_prefix(" D ")
            .or_else(|| change.strip_prefix("D  "));
        if !deleted.is_some_and(|path| excluded.iter().any(|entry| entry == path)) {
            return Err(format!(
                "{} has a change outside the bench exclusions: {change:?}",
                root.display()
            ));
        }
    }
    Ok(())
}

fn command_for(program: &str, root: &Path, args: &[impl AsRef<std::ffi::OsStr>]) -> Command {
    let mut command = Command::new(program);
    git_environment(&mut command);
    command
        .args([
            "--no-pager",
            "--literal-pathspecs",
            "-c",
            "protocol.allow=never",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "color.ui=false",
        ])
        .args(args)
        .current_dir(git_compatible(root))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn git_environment(command: &mut Command) {
    // Git environment overrides can redirect a command to another repository.
    // Read history without lazy network fetches, pagers, external diff drivers,
    // fsmonitor hooks, or an index lock. Use only objects already present in
    // the checkout's repository.
    command
        .env_clear()
        .env(
            "PATH",
            if cfg!(windows) {
                r"C:\Program Files\Git\cmd;C:\Windows\System32"
            } else {
                "/usr/bin:/bin"
            },
        )
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0");
}

async fn git(root: &Path, args: &[impl AsRef<std::ffi::OsStr>]) -> Result<String, String> {
    let mut child = tokio::process::Command::from(command_for("git", root, args))
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("starting git: {error}"))?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    async fn read(mut stream: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
        use tokio::io::AsyncReadExt;
        let mut bytes = Vec::new();
        (&mut stream)
            .take((MAX_OUTPUT + 1) as u64)
            .read_to_end(&mut bytes)
            .await?;
        // Drain the pipe without growing the result, so git can exit normally.
        tokio::io::copy(&mut stream, &mut tokio::io::sink()).await?;
        Ok(bytes)
    }
    let (status, mut out, mut err) = tokio::time::timeout(TIMEOUT, async {
        tokio::try_join!(child.wait(), read(stdout), read(stderr))
    })
    .await
    .map_err(|_| "git_read timed out".to_owned())?
    .map_err(|error| format!("reading git output: {error}"))?;
    if !status.success() {
        err.truncate(MAX_OUTPUT);
        return Err(format!(
            "git failed: {}",
            String::from_utf8_lossy(&err).trim()
        ));
    }
    let truncated = out.len() > MAX_OUTPUT;
    out.truncate(MAX_OUTPUT);
    Ok(git_reply(
        String::from_utf8_lossy(&out).into_owned(),
        truncated,
    ))
}

fn git_reply(mut text: String, truncated: bool) -> String {
    let footer = "\n[git output truncated; narrow the paths or refs in git_read to see more.]";
    if !truncated && crate::tool_output::fits(&text) {
        return text;
    }
    let cut = crate::tool_output::prefix_end("", &text, footer);
    if cut < text.len() {
        text.truncate(text[..cut].rfind('\n').unwrap_or(cut));
    }
    text.push_str(footer);
    text
}

#[cfg(test)]
mod review_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn lab_git_does_not_inherit_a_module_environment_marker() {
        const MARKER: &str = "MC_LAB_TEST_ENV_MARKER";
        if std::env::var_os(MARKER).is_none() {
            let result = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "dreamer::lab::git::review_tests::lab_git_does_not_inherit_a_module_environment_marker", "--nocapture"])
                .env(MARKER, "fixture")
                .output().unwrap();
            let output = String::from_utf8_lossy(&result.stdout);
            assert!(output.contains("running 1 test"), "{output}");
            assert!(
                result.status.success(),
                "{output}\n{}",
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        let mut probe = Command::new("/usr/bin/env");
        git_environment(&mut probe);
        let result = probe.output().unwrap();
        assert!(result.status.success());
        let env = String::from_utf8(result.stdout).unwrap();
        assert!(!env.contains(MARKER), "git inherited the test marker");
        assert!(env.lines().any(|line| line == "LC_ALL=C"));
    }

    #[tokio::test]
    async fn lab_git_allows_five_commands_without_running_textconv() {
        let repo = tempfile::tempdir().unwrap();
        let raw = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        raw(&["init", "-q"]);
        raw(&["config", "user.email", "lab@example.invalid"]);
        raw(&["config", "user.name", "Lab test"]);
        raw(&["config", "diff.sample.textconv", "wc -l"]);
        std::fs::write(
            repo.path().join(".gitattributes"),
            "fixture.log diff=sample\n",
        )
        .unwrap();
        std::fs::write(repo.path().join("fixture.log"), "original raw line\n").unwrap();
        raw(&["add", "."]);
        raw(&["commit", "-qm", "before"]);
        std::fs::write(
            repo.path().join("fixture.log"),
            "original raw line\nnew raw line\n",
        )
        .unwrap();
        raw(&["commit", "-qam", "after"]);
        let checkout = repo.path().canonicalize().unwrap();
        for (command, refs, options) in [
            ("blame", vec![], vec![]),
            ("show", vec![], vec![]),
            ("diff", vec!["HEAD~1", "HEAD"], vec![]),
            ("show", vec![], vec!["-p"]),
            ("diff", vec!["HEAD~1", "HEAD"], vec!["-p"]),
            ("log", vec![], vec!["-p"]),
            ("ls-files", vec![], vec![]),
        ] {
            let request: Request = serde_json::from_value(serde_json::json!({
                "checkout":"fixture", "command":command, "refs":refs,
                "options":options, "paths":["fixture.log"]
            }))
            .unwrap();
            let output = request.read(&checkout).await.unwrap();
            let expected = if command == "ls-files" {
                "fixture.log"
            } else {
                "new raw line"
            };
            assert!(
                output.contains(expected),
                "{command} did not return {expected:?}: {output}"
            );
        }
    }

    fn repository(commits: usize) -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        let raw = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .status()
                .unwrap();
            assert!(status.success(), "{args:?}");
        };
        raw(&["init", "-q"]);
        raw(&["config", "user.email", "lab@example.invalid"]);
        raw(&["config", "user.name", "Lab test"]);
        for n in 1..=commits {
            std::fs::write(repo.path().join("notes.txt"), format!("line {n}\n")).unwrap();
            raw(&["add", "."]);
            raw(&["commit", "-qm", &format!("change {n}")]);
        }
        repo
    }

    fn request(command: &str, refs: &[&str], options: &[&str]) -> Request {
        serde_json::from_value(
            serde_json::json!({"command":command, "refs":refs, "options":options}),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn git_log_takes_a_count_in_every_spelling_and_place_up_to_the_cap() {
        let repo = repository(4);
        let root = repo.path().canonicalize().unwrap();
        for count in [
            &["-3"][..],
            &["-n3"],
            &["-n 3"],
            &["-n", "3"],
            &["--max-count=3"],
        ] {
            let options = [&["--oneline"], count].concat();
            let in_refs = [count, &["HEAD"]].concat();
            for request in [
                request("log", &[], &options),
                request("log", count, &["--oneline"]),
                request("log", &in_refs, &["--oneline"]),
            ] {
                let log = request.read(&root).await.unwrap();
                assert_eq!(log.lines().count(), 3, "{count:?}: {log}");
                assert!(log.lines().next().unwrap().ends_with("change 4"), "{log}");
            }
        }
        for (count, cap) in [
            ("-39", "--max-count=39"),
            ("-41", "--max-count=40"),
            ("--max-count=99999999999999999999999", "--max-count=40"),
        ] {
            for request in [request("log", &[], &[count]), request("log", &[count], &[])] {
                let args = request.arguments(&root).await.unwrap();
                let last = args.iter().rfind(|arg| arg.starts_with("--max-count="));
                assert_eq!(last.map(String::as_str), Some(cap), "{args:?}");
                assert!(
                    !args.iter().any(|arg| arg == count && arg != cap),
                    "{args:?}"
                );
            }
        }
        for (count, name) in [
            (&["-0"][..], "-0"),
            (&["-n"], "-n"),
            (&["-n", "x"], "-n"),
            (&["--max-count=-1"], "--max-count=-1"),
        ] {
            let error = request("log", &[], count).read(&root).await.unwrap_err();
            assert_eq!(error, format!("git log does not allow option {name:?}; allowed: --oneline, --stat, -p, --name-only, --name-status, and a count such as -3 (at most 40)"));
        }
    }

    #[tokio::test]
    async fn git_show_ignores_a_count_of_one_and_points_to_log_for_more() {
        let repo = repository(2);
        let root = repo.path().canonicalize().unwrap();
        for count in [
            &["-1"][..],
            &["-n1"],
            &["-n 1"],
            &["-n", "1"],
            &["--max-count=1"],
        ] {
            let options = [&["--oneline"], count].concat();
            let args = request("show", &[], &options)
                .arguments(&root)
                .await
                .unwrap();
            assert!(
                !args.iter().any(|arg| count.contains(&arg.as_str())),
                "{args:?}"
            );
            let shown = request("show", &[], &options).read(&root).await.unwrap();
            assert!(
                shown.contains("change 2") && !shown.contains("change 1"),
                "{shown}"
            );
        }
        for count in [&["-3"][..], &["-n", "3"], &["--max-count=3"]] {
            let error = request("show", &[], count).read(&root).await.unwrap_err();
            assert!(error.contains("use log with a count"), "{error}");
        }
    }

    #[tokio::test]
    async fn git_options_that_only_read_keep_every_fixed_flag() {
        let repo = repository(2);
        let root = repo.path().canonicalize().unwrap();
        for (command, refs, option, expected) in [
            ("log", &[][..], "--name-only", "\nnotes.txt"),
            ("log", &[], "--name-status", "M\tnotes.txt"),
            ("show", &[], "-p", "+line 2"),
            ("show", &[], "--name-status", "M\tnotes.txt"),
            ("show", &[], "--oneline", " change 2\n"),
            ("diff", &["HEAD~1", "HEAD"], "-p", "+line 2"),
        ] {
            let args = request(command, refs, &[option])
                .arguments(&root)
                .await
                .unwrap();
            let spec = COMMANDS.iter().find(|spec| spec.name == command).unwrap();
            for flag in spec.fixed {
                assert!(args.iter().any(|arg| arg == flag), "{flag}: {args:?}");
            }
            let output = request(command, refs, &[option]).read(&root).await.unwrap();
            assert!(output.contains(expected), "{command} {option}: {output}");
        }
        for (command, refs, option, allowed) in [
            (
                "diff",
                &["HEAD~1", "HEAD"][..],
                "-3",
                "allowed: --stat, -p, --name-only, --name-status",
            ),
            (
                "show",
                &[],
                "--textconv",
                "allowed: --oneline, --stat, -p, --name-only, --name-status",
            ),
            ("blame", &[], "-w", "it takes no options"),
        ] {
            let error = request(command, refs, &[option])
                .read(&root)
                .await
                .unwrap_err();
            assert_eq!(
                error,
                format!("git {command} does not allow option {option:?}; {allowed}")
            );
        }
    }
}
