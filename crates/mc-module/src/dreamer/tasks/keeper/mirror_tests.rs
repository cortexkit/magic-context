use filetime::{set_file_mtime, FileTime};

use super::*;
use crate::dreamer::checkout::{run_git_within, GIT_TIMEOUT};
use crate::dreamer::tasks::keeper::lines::Lines;

fn git(path: &Path, args: &[&str]) -> String {
    run_git_within(path, args, GIT_TIMEOUT)
        .unwrap_or_else(|error| panic!("git {args:?} in {}: {error}", path.display()))
        .trim()
        .to_owned()
}

fn init(path: &Path) {
    fs::create_dir(path).unwrap();
    git(path, &["init", "-b", "main"]);
    git(path, &["config", "user.name", "Keeper Test"]);
    git(path, &["config", "user.email", "keeper@example.invalid"]);
    git(path, &["config", "core.autocrlf", "false"]);
    git(path, &["config", "commit.gpgsign", "false"]);
}

fn commit(path: &Path, subject: &str) -> String {
    git(path, &["add", "--all"]);
    git(path, &["commit", "-m", subject]);
    git(path, &["rev-parse", "HEAD"])
}

fn shown(path: &Path, branches: &[&str]) -> Lines {
    let branches = branches
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    Lines::discover(path, &branches).unwrap()
}

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let scratch = tempfile::tempdir().unwrap();
    let worktree = scratch.path().join("project");
    init(&worktree);
    let cache = scratch.path().join("cache");
    (scratch, worktree, cache)
}

fn mirror(cache: &Path, lines: &Lines) -> Mirror {
    Mirror::refresh_under(cache, "project-id", &lines.shown).unwrap()
}

fn bytes(root: &Path, path: &str) -> Vec<u8> {
    fs::read(root.join(path)).unwrap()
}

#[test]
fn cache_uses_the_platform_folder_rather_than_the_module_store() {
    use std::ffi::OsString;

    struct Env(BTreeMap<&'static str, PathBuf>);
    impl EnvSource for Env {
        fn var_os(&self, name: &str) -> Option<OsString> {
            self.0.get(name).cloned().map(PathBuf::into_os_string)
        }
    }
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().join("fake-home");
    let data = scratch.path().join("not-the-cache");
    let env = Env(BTreeMap::from([
        ("XDG_CACHE_HOME", scratch.path().join("xdg-cache")),
        ("LOCALAPPDATA", scratch.path().join("local-app-data")),
        ("MAGIC_CONTEXT_STORAGE_DIR", data.clone()),
    ]));
    let cache = platform_cache(&env, || Some(home.clone())).unwrap();
    let expected = if cfg!(target_os = "macos") {
        home.join("Library/Caches")
    } else if cfg!(windows) {
        scratch.path().join("local-app-data")
    } else {
        let relative = Env(BTreeMap::from([(
            "XDG_CACHE_HOME",
            PathBuf::from("relative"),
        )]));
        assert_eq!(
            platform_cache(&relative, || Some(home.clone())),
            Some(home.join(".cache"))
        );
        scratch.path().join("xdg-cache")
    };
    let empty = Mirror::refresh_under(&cache, "id", &[]).unwrap();
    assert_eq!(empty.root(), expected.join("magic-context/keeper/id"));
    assert!(!data.exists());
    assert!(Mirror::refresh_under(&cache, "../escape", &[]).is_err());
}

#[test]
fn discovery_uses_tip_worktrees_and_keeps_slashes_in_line_names() {
    let (scratch, worktree, cache) = fixture();
    fs::write(worktree.join("same.txt"), b"no worktree\n").unwrap();
    commit(&worktree, "unavailable");
    git(&worktree, &["branch", "release/missing"]);
    fs::write(worktree.join("same.txt"), b"release\n").unwrap();
    let release = commit(&worktree, "release");
    let linked = scratch.path().join("release with spaces");
    git(
        &worktree,
        &[
            "worktree",
            "add",
            "-b",
            "release/v1",
            linked.to_str().unwrap(),
        ],
    );
    fs::write(worktree.join("same.txt"), b"main\n").unwrap();
    let main = commit(&worktree, "main");
    git(
        &worktree,
        &["commit", "--allow-empty", "-m", "advance to a third tip"],
    );
    let newest = git(&worktree, &["rev-parse", "HEAD"]);
    git(&worktree, &["branch", "alias-of-current"]);

    // The later spelling bears a different commit and has a detached checkout.
    git(
        &worktree,
        &["update-ref", "refs/remotes/origin/Release/v1", &main],
    );
    let detached = scratch.path().join("detached");
    git(
        &worktree,
        &[
            "worktree",
            "add",
            "--detach",
            detached.to_str().unwrap(),
            &main,
        ],
    );

    let branches = [
        "alias-of-current",
        "release/v1",
        "Release/v1",
        "release/missing",
    ];
    let lines = shown(&linked, &branches);
    assert_eq!(
        lines
            .live
            .iter()
            .map(|line| line.name.as_str())
            .collect::<Vec<_>>(),
        ["main", "release/v1", "Release/v1", "release/missing"]
    );
    assert_eq!(
        lines
            .shown
            .iter()
            .map(|line| (line.name.as_str(), line.commit.as_str()))
            .collect::<Vec<_>>(),
        [("main", newest.as_str()), ("release/v1", release.as_str())]
    );
    let first = mirror(&cache, &lines);
    assert_eq!(bytes(first.root(), "main/same.txt"), b"main\n");
    assert_eq!(bytes(first.root(), "release/v1/same.txt"), b"release\n");
    assert_eq!(
        first
            .watch(&lines.shown, "release/v1/same.txt:2-4")
            .unwrap()
            .line,
        "release/v1"
    );
    assert!(first.watch(&lines.shown, "Release/v1/same.txt:2").is_err());

    git(&worktree, &["worktree", "remove", linked.to_str().unwrap()]);
    git(
        &worktree,
        &["worktree", "remove", detached.to_str().unwrap()],
    );
    let lines = shown(&worktree, &branches);
    let second = mirror(&cache, &lines);
    assert_eq!(
        lines
            .shown
            .iter()
            .map(|line| line.name.as_str())
            .collect::<Vec<_>>(),
        ["main"]
    );
    assert!(!second.root().join("release").exists());
    assert!(second.watch(&lines.shown, "same.txt").is_err());
    assert!(second.watch(&lines.shown, "main/same.txt").is_ok());

    // The project folder is not a fallback when no worktree is at main's tip.
    git(&worktree, &["checkout", "--detach", &main]);
    let none = shown(&worktree, &[]);
    assert!(none.shown.is_empty());
    assert_eq!(
        fs::read_dir(mirror(&cache, &none).root()).unwrap().count(),
        0
    );
}

#[test]
fn refresh_preserves_unchanged_bytes_and_prunes_stale_paths() {
    let (_scratch, worktree, cache) = fixture();
    for path in [
        "changed",
        "unchanged",
        "rm-cached",
        "removed",
        "rename-from",
        "big",
    ] {
        fs::write(worktree.join(path), b"old!").unwrap();
    }
    fs::write(worktree.join(".gitignore"), b"ignored\n").unwrap();
    fs::write(worktree.join("ignored"), b"not tracked").unwrap();
    commit(&worktree, "fixture");
    let lines = shown(&worktree, &[]);
    let first = mirror(&cache, &lines);
    assert_eq!(first.root(), cache.join("magic-context/keeper/project-id"));
    assert!(!first.root().join("main/ignored").exists());

    let old_stamp = FileTime::from_unix_time(1_000_000_000, 0);
    let unchanged = first.root().join("main/unchanged");
    set_file_mtime(&unchanged, old_stamp).unwrap();
    let source_stamp =
        FileTime::from_last_modification_time(&worktree.join("changed").metadata().unwrap());
    fs::write(worktree.join("changed"), b"new!").unwrap();
    set_file_mtime(worktree.join("changed"), source_stamp).unwrap();
    git(&worktree, &["rm", "--cached", "rm-cached"]);
    fs::remove_file(worktree.join("removed")).unwrap();
    git(&worktree, &["mv", "rename-from", "rename-to"]);
    File::options()
        .write(true)
        .open(worktree.join("big"))
        .unwrap()
        .set_len(MAX_FILE_BYTES + 1)
        .unwrap();
    fs::write(worktree.join("at-limit"), vec![3; MAX_FILE_BYTES as usize]).unwrap();
    git(&worktree, &["add", "at-limit"]);

    let second = mirror(&cache, &lines);
    assert_eq!(bytes(second.root(), "main/changed"), b"new!");
    assert_eq!(bytes(second.root(), "main/rename-to"), b"old!");
    assert_eq!(
        bytes(second.root(), "main/at-limit").len() as u64,
        MAX_FILE_BYTES
    );
    assert_eq!(
        FileTime::from_last_modification_time(&unchanged.metadata().unwrap()),
        old_stamp
    );
    let entries = fs::read_dir(second.root().join("main"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        entries,
        [
            ".gitignore",
            "at-limit",
            "changed",
            "rename-to",
            "unchanged"
        ]
        .map(str::to_owned)
        .into()
    );

    let watched = second.watch(&lines.shown, "main/changed:5").unwrap();
    fs::remove_dir_all(second.root()).unwrap();
    let rebuilt = mirror(&cache, &lines);
    assert_eq!(rebuilt.files, second.files);
    assert_eq!(
        rebuilt.watch(&lines.shown, "main/changed:5").unwrap(),
        watched
    );
    assert_eq!(bytes(rebuilt.root(), "main/changed"), b"new!");
}

#[test]
fn watched_hash_is_from_the_mirror_not_the_live_worktree() {
    let (_scratch, worktree, cache) = fixture();
    fs::write(worktree.join("file"), b"hello").unwrap();
    fs::write(worktree.join("untracked"), b"untracked").unwrap();
    git(&worktree, &["add", "file"]);
    git(&worktree, &["commit", "-m", "tracked file"]);
    let lines = shown(&worktree, &[]);
    let first = mirror(&cache, &lines);
    let at_line = first.watch(&lines.shown, "main/file:42").unwrap();
    assert_eq!(at_line.path, Path::new("file"));
    assert_eq!(
        at_line.sha256,
        "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    );
    assert_eq!(at_line, first.watch(&lines.shown, "main/file:2-5").unwrap());
    assert!(at_line.unchanged(&lines.shown));

    fs::write(worktree.join("file"), b"live edit").unwrap();
    let at_submit = first.watch(&lines.shown, "main/file").unwrap();
    assert_eq!(at_submit, at_line);
    assert!(!at_submit.unchanged(&lines.shown));
    File::options()
        .write(true)
        .open(worktree.join("file"))
        .unwrap()
        .set_len(MAX_FILE_BYTES + 1)
        .unwrap();
    assert_eq!(first.watch(&lines.shown, "main/file").unwrap(), at_line);
    assert!(!at_line.unchanged(&lines.shown));

    fs::write(
        first.root().join("main/untracked"),
        b"not part of the mirror snapshot",
    )
    .unwrap();
    for reference in [
        "file",
        "other/file",
        "main/../file",
        "main//file",
        "main/./file",
        "main/file:",
        "main/untracked",
        "main/absent",
    ] {
        assert!(first
            .watch(&lines.shown, reference)
            .unwrap_err()
            .contains(reference));
    }
    fs::remove_file(worktree.join("file")).unwrap();
    assert!(first.watch(&lines.shown, "main/file").is_err());
    assert!(!at_line.unchanged(&lines.shown));
    assert!(!at_line.unchanged(&[]));
    fs::create_dir(worktree.join("file")).unwrap();
    assert!(first.watch(&lines.shown, "main/file").is_err());
    fs::remove_dir(worktree.join("file")).unwrap();
    fs::write(worktree.join("file"), b"hello").unwrap();
    fs::remove_file(first.root().join("main/file")).unwrap();
    assert!(first.watch(&lines.shown, "main/file").is_err());
}

#[cfg(unix)]
#[test]
fn symlinks_and_special_files_are_neither_read_nor_cited() {
    use std::os::unix::fs::symlink;

    let (scratch, worktree, cache) = fixture();
    let outside = scratch.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("leaf"), b"outside data").unwrap();
    fs::create_dir(worktree.join("dir")).unwrap();
    fs::write(worktree.join("dir/leaf"), b"tracked").unwrap();
    fs::write(worktree.join("target"), b"tracked inside").unwrap();
    fs::write(worktree.join("link"), b"tracked before link").unwrap();
    fs::write(worktree.join("fifo"), b"tracked before fifo").unwrap();
    commit(&worktree, "fixture");
    let lines = shown(&worktree, &[]);
    let first = mirror(&cache, &lines);
    let watched = first.watch(&lines.shown, "main/dir/leaf").unwrap();
    fs::remove_dir_all(worktree.join("dir")).unwrap();
    symlink(&outside, worktree.join("dir")).unwrap();
    fs::remove_file(worktree.join("link")).unwrap();
    symlink("target", worktree.join("link")).unwrap();
    fs::remove_file(worktree.join("fifo")).unwrap();
    nix::unistd::mkfifo(&worktree.join("fifo"), nix::sys::stat::Mode::S_IRWXU).unwrap();
    for path in ["dir/leaf", "link", "fifo"] {
        assert!(first.watch(&lines.shown, &format!("main/{path}")).is_err());
    }
    assert!(!watched.unchanged(&lines.shown));
    let second = mirror(&cache, &lines);
    for path in ["dir", "link", "fifo"] {
        assert!(second
            .root()
            .join("main")
            .join(path)
            .symlink_metadata()
            .is_err());
    }
    assert_eq!(bytes(second.root(), "main/target"), b"tracked inside");
    fs::remove_file(second.root().join("main/target")).unwrap();
    symlink(outside.join("leaf"), second.root().join("main/target")).unwrap();
    assert!(second.watch(&lines.shown, "main/target").is_err());
    let repaired = mirror(&cache, &lines);
    assert_eq!(bytes(repaired.root(), "main/target"), b"tracked inside");
    assert_eq!(bytes(&outside, "leaf"), b"outside data");
}

// macOS file systems refuse names that are not valid UTF-8 (EILSEQ), so such a
// name can't be checked out there and the case can't arise.
#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn tracked_names_use_the_original_git_path_bytes() {
    use std::os::unix::ffi::OsStrExt;

    let (_scratch, worktree, cache) = fixture();
    let path = Path::new(std::ffi::OsStr::from_bytes(b"not-UTF8-\xff\nfile"));
    fs::write(worktree.join(path), b"tracked").unwrap();
    commit(&worktree, "fixture");
    fs::write(
        worktree.join("not-UTF8-\u{fffd}\nfile"),
        b"untracked lookalike",
    )
    .unwrap();
    let cached = mirror(&cache, &shown(&worktree, &[]));
    assert_eq!(
        fs::read(cached.root().join("main").join(path)).unwrap(),
        b"tracked"
    );
    assert!(!cached.root().join("main/not-UTF8-\u{fffd}\nfile").exists());
}

#[test]
fn initialized_submodule_files_at_each_depth_can_be_watched() {
    fn add_submodule(repo: &Path, source: &Path, path: &str) {
        git(
            repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.to_str().unwrap(),
                path,
            ],
        );
    }

    let (scratch, worktree, cache) = fixture();
    let leaf = scratch.path().join("leaf");
    init(&leaf);
    fs::write(leaf.join("symbol"), b"nested implementation").unwrap();
    commit(&leaf, "nested module");
    let parent = scratch.path().join("parent");
    init(&parent);
    fs::write(parent.join("source"), b"parent implementation").unwrap();
    commit(&parent, "initial parent");
    add_submodule(&parent, &leaf, "nested");
    commit(&parent, "parent with submodule");

    fs::write(worktree.join("source"), b"project implementation").unwrap();
    commit(&worktree, "initial project");
    add_submodule(&worktree, &parent, "modules/current");
    add_submodule(&worktree, &leaf, "modules/unused");
    git(
        &worktree,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--recursive",
        ],
    );
    commit(&worktree, "project with submodules");
    git(
        &worktree,
        &["submodule", "deinit", "-f", "--", "modules/unused"],
    );

    let lines = shown(&worktree, &[]);
    let first = mirror(&cache, &lines);
    assert_eq!(
        bytes(first.root(), "main/modules/current/source"),
        b"parent implementation"
    );
    assert_eq!(
        bytes(first.root(), "main/modules/current/nested/symbol"),
        b"nested implementation"
    );
    assert!(!first.root().join("main/modules/unused").exists());
    assert!(!first.root().join("main/modules/current/.git").exists());
    let watched = first
        .watch(&lines.shown, "main/modules/current/nested/symbol:12")
        .unwrap();
    assert!(watched.unchanged(&lines.shown));
    fs::write(
        worktree.join("modules/current/nested/symbol"),
        b"edited nested implementation",
    )
    .unwrap();
    assert!(!watched.unchanged(&lines.shown));
    let second = mirror(&cache, &lines);
    assert_eq!(
        bytes(second.root(), "main/modules/current/nested/symbol"),
        b"edited nested implementation"
    );
}
