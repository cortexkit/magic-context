//! Bounded Git reads outside the transform.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long one git command may run before it is killed.
pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Output past this many bytes is a failure, not a truncated answer.
const GIT_MAX_OUTPUT: usize = 64 * 1024 * 1024;

pub(crate) fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Run git in `root` and return what it prints, or why it failed, killing
/// it after `timeout`.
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
mod tests {
    use super::*;

    /// A child that prints far more than the limit costs no more memory than one
    /// that prints just over it, and is still read to its end.
    #[test]
    fn a_pipe_is_read_to_its_end_but_kept_only_past_the_limit() {
        struct Child {
            left: usize,
        }
        impl std::io::Read for Child {
            fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
                let read = into.len().min(self.left).min(4096);
                into[..read].fill(b'x');
                self.left -= read;
                Ok(read)
            }
        }
        let max = 10_000;
        for (printed, kept) in [
            (0, 0),
            (max - 1, max - 1),
            (max, max),
            (max + 1, max + 1),
            (max * 500, max + 1),
        ] {
            let mut child = Child { left: printed };
            let output = keep_output(&mut child, max);
            assert_eq!(output.len(), kept, "{printed} bytes printed");
            assert!(output.capacity() <= max * 4, "{}", output.capacity());
            assert_eq!(child.left, 0, "{printed} bytes printed");
        }
    }
}
