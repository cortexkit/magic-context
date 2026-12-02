//! Every runtime and thread in the module's code protects its threads
//! (`thread_protection`), and the protection runs once on each thread a
//! runtime starts.
//!
//! The scan reads the module's production source as the other source checks
//! do ([`crate::embedded_text_tests`]): test modules, test files and the files
//! of modules compiled for tests only are left out. In what is left:
//! - a Tokio runtime builder (`new_multi_thread()`, `new_current_thread()`)
//!   registers `thread_protection::runtime_thread_start` with
//!   `on_thread_start` before its `.build()`; `Runtime::new()` and
//!   `#[tokio::main]` cannot register the hook and are refused;
//! - a standard-library thread (`thread::spawn`, `thread::Builder::new()`
//!   and its `.spawn`, and any `.spawn` given a closure, as scoped threads
//!   are) runs a closure whose first statement calls `thread_protection`;
//! - `main` calls `thread_protection::protect_current_thread` first.
//!
//! Threads that dependencies start inside the process never pass through
//! the module's code, so no scan of it can cover them.

use std::path::Path;

use crate::category_names_tests::test_only_files;
use crate::embedded_text_tests::{production_source, rust_sources};
use crate::thread_protection::{calls_on_this_thread, runtime_thread_start};

/// What the scan found in one source: the sites it checked, and each
/// unprotected one as `line: what`.
#[derive(Debug, Default)]
struct Scan {
    runtimes: usize,
    threads: usize,
    unprotected: Vec<String>,
}

fn line_of(source: &str, at: usize) -> usize {
    source[..at].matches('\n').count() + 1
}

/// Every start of `needle` in `source`.
fn starts<'a>(source: &'a str, needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    source.match_indices(needle).map(|(at, _)| at)
}

/// Whether the text from `at` on is a closure whose body opens with a call
/// into `thread_protection`. `at` is just past the opening parenthesis of
/// the call that receives the closure.
fn closure_protects_first(source: &str, at: usize) -> bool {
    let rest = source[at..].trim_start();
    let rest = rest.strip_prefix("move").unwrap_or(rest).trim_start();
    let Some(params) = rest.strip_prefix('|') else {
        return false;
    };
    let Some(close) = params.find('|') else {
        return false;
    };
    let after = &params[close + 1..];
    let Some(open) = after.find('{') else {
        return false;
    };
    let between = after[..open].trim();
    if !(between.is_empty() || between.starts_with("->")) {
        return false;
    }
    let body = &after[open + 1..];
    let first = &body[..body.find([';', '{']).unwrap_or(body.len())];
    first.contains("thread_protection::protect_")
}

/// Whether the closure-taking call that starts at `at` (just past its
/// opening parenthesis) is given a closure at all.
fn takes_closure(source: &str, at: usize) -> bool {
    let rest = source[at..].trim_start();
    let rest = rest.strip_prefix("move").unwrap_or(rest).trim_start();
    rest.starts_with('|')
}

fn scan(source: &str) -> Scan {
    let mut found = Scan::default();
    for builder in ["new_multi_thread()", "new_current_thread()"] {
        for at in starts(source, builder) {
            found.runtimes += 1;
            let chain = &source[at..];
            let chain = &chain[..chain.find(".build()").unwrap_or(chain.len())];
            let hooked = chain.find(".on_thread_start(").is_some_and(|hook| {
                let argument = &chain[hook + ".on_thread_start(".len()..];
                let argument = &argument[..argument.find(')').unwrap_or(argument.len())];
                argument
                    .trim()
                    .ends_with("thread_protection::runtime_thread_start")
            });
            if !hooked {
                found.unprotected.push(format!(
                    "{}: runtime built without on_thread_start(thread_protection::runtime_thread_start)",
                    line_of(source, at)
                ));
            }
        }
    }
    for refused in ["Runtime::new()", "#[tokio::main"] {
        for at in starts(source, refused) {
            found.runtimes += 1;
            found.unprotected.push(format!(
                "{}: {refused} cannot register the thread protection hook; use a Builder",
                line_of(source, at)
            ));
        }
    }
    // The opening parenthesis of each `.spawn(` a std thread starts from.
    let mut spawns = std::collections::BTreeSet::new();
    for at in starts(source, "thread::spawn(") {
        spawns.insert(at + "thread::spawn(".len());
    }
    for at in starts(source, "thread::Builder::new()") {
        match source[at..].find(".spawn(") {
            Some(spawn) => {
                spawns.insert(at + spawn + ".spawn(".len());
            }
            None => found.unprotected.push(format!(
                "{}: thread::Builder without a .spawn( the scan can check",
                line_of(source, at)
            )),
        }
    }
    for at in starts(source, ".spawn(") {
        let argument = at + ".spawn(".len();
        if takes_closure(source, argument) {
            spawns.insert(argument);
        }
    }
    for at in spawns {
        found.threads += 1;
        if !closure_protects_first(source, at) {
            found.unprotected.push(format!(
                "{}: std thread whose first statement does not call thread_protection",
                line_of(source, at)
            ));
        }
    }
    found
}

/// Whether `main`'s first statement protects the main thread.
fn main_protects_first(source: &str) -> bool {
    let Some(at) = source.find("fn main(") else {
        return false;
    };
    let body = &source[at..];
    let Some(open) = body.find('{') else {
        return false;
    };
    let body = &body[open + 1..];
    let first = &body[..body.find([';', '{']).unwrap_or(body.len())];
    first.contains("thread_protection::protect_current_thread()")
}

#[test]
fn every_runtime_and_std_thread_in_the_modules_code_protects_its_threads() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src = root.join("src");
    let mut files = Vec::new();
    rust_sources(&src, &mut files);
    files.sort();
    assert!(files.len() > 100, "the scan found the module's sources");
    let test_only = test_only_files(&src);
    let (mut runtimes, mut threads, mut unprotected) = (0, 0, Vec::new());
    for file in files {
        if test_only.contains(&file) {
            continue;
        }
        let relative = file.strip_prefix(root).unwrap().display().to_string();
        let source = production_source(&std::fs::read_to_string(&file).unwrap());
        let found = scan(&source);
        runtimes += found.runtimes;
        threads += found.threads;
        unprotected.extend(
            found
                .unprotected
                .into_iter()
                .map(|site| format!("{relative}:{site}")),
        );
        if relative == "src/main.rs" && !main_protects_first(&source) {
            unprotected.push(format!(
                "{relative}: main does not call thread_protection::protect_current_thread() first"
            ));
        }
    }
    // The module's code builds three runtimes (the module's, the lab
    // command's client and the dreamer's) and starts at least eight std
    // threads; fewer means the scan stopped seeing them.
    assert!(runtimes >= 3, "the scan found {runtimes} runtimes");
    assert!(threads >= 8, "the scan found {threads} std threads");
    assert!(
        unprotected.is_empty(),
        "threads that start unprotected; see thread_protection:\n{}",
        unprotected.join("\n")
    );
}

#[test]
fn the_scan_finds_each_unprotected_runtime_and_thread() {
    let source = r#"
fn hooked() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .on_thread_start(crate::thread_protection::runtime_thread_start)
        .enable_all()
        .build();
}
fn bare() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let other = tokio::runtime::Runtime::new();
}
fn protected() {
    std::thread::spawn(move || {
        crate::thread_protection::protect_or_abort("x");
        work();
    });
    std::thread::Builder::new()
        .name("x".into())
        .spawn(move || -> std::io::Result<()> {
            crate::thread_protection::protect_current_thread()?;
            Ok(())
        });
}
fn exposed() {
    std::thread::spawn(move || {
        work();
        crate::thread_protection::protect_or_abort("x");
    });
    std::thread::spawn(work);
    std::thread::scope(|scope| {
        scope.spawn(|| work());
    });
    let child = command.spawn();
    tokio::spawn(async move { work() });
}
"#;
    let found = scan(source);
    assert_eq!((found.runtimes, found.threads), (3, 5), "{found:?}");
    assert_eq!(
        found.unprotected,
        [
            "9: runtime built without on_thread_start(thread_protection::runtime_thread_start)",
            "12: Runtime::new() cannot register the thread protection hook; use a Builder",
            "27: std thread whose first statement does not call thread_protection",
            "31: std thread whose first statement does not call thread_protection",
            "33: std thread whose first statement does not call thread_protection",
        ],
    );
    assert!(main_protects_first(
        "fn main() {\n    if let Err(error) = x::thread_protection::protect_current_thread() {\n        return;\n    }\n}"
    ));
    assert!(!main_protects_first(
        "fn main() {\n    let started = now();\n    x::thread_protection::protect_current_thread();\n}"
    ));
}

/// The protection calls each runtime thread made, read on a worker thread and
/// on a blocking-pool thread.
fn calls_on_runtime_threads(runtime: &tokio::runtime::Runtime) -> (u32, u32) {
    runtime.block_on(async {
        let worker = tokio::spawn(async { calls_on_this_thread() });
        let blocking = tokio::task::spawn_blocking(calls_on_this_thread);
        (worker.await.unwrap(), blocking.await.unwrap())
    })
}

#[test]
fn the_dreamer_runtime_protects_each_worker_and_blocking_thread_once() {
    let runtime = crate::dreamer::runtime::build().unwrap();
    // Ask every worker: each runs its own tasks, and each protected itself
    // exactly once when it started.
    let calls: Vec<u32> = runtime.block_on(async {
        let mut tasks = Vec::new();
        for _ in 0..16 {
            tasks.push(tokio::spawn(async {
                tokio::task::yield_now().await;
                calls_on_this_thread()
            }));
        }
        let mut calls = Vec::new();
        for task in tasks {
            calls.push(task.await.unwrap());
        }
        calls
    });
    assert!(calls.iter().all(|&count| count == 1), "{calls:?}");
    assert_eq!(calls_on_runtime_threads(&runtime), (1, 1));
}

#[test]
fn a_current_thread_runtime_with_the_hook_protects_its_blocking_threads_once() {
    // The shape of the `ck-mc lab` client runtime: the caller's thread drives
    // it, and only its blocking pool starts threads.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .on_thread_start(runtime_thread_start)
        .enable_all()
        .build()
        .unwrap();
    let caller = calls_on_this_thread();
    let blocking = runtime
        .block_on(async { tokio::task::spawn_blocking(calls_on_this_thread).await })
        .unwrap();
    assert_eq!(blocking, 1);
    // The caller's thread is not one the runtime started.
    assert_eq!(calls_on_this_thread(), caller);
}

#[test]
fn protect_or_abort_protects_a_std_thread_once() {
    let calls = std::thread::spawn(|| {
        crate::thread_protection::protect_or_abort("test");
        calls_on_this_thread()
    })
    .join()
    .unwrap();
    assert_eq!(calls, 1);
}

/// Whether this process may open the calling thread with
/// `THREAD_SUSPEND_RESUME`, or the Windows error that refused it.
#[cfg(windows)]
#[allow(unsafe_code)]
fn open_this_thread_to_suspend() -> Result<(), u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Threading::{
        GetCurrentThreadId, OpenThread, THREAD_SUSPEND_RESUME,
    };
    // SAFETY: OpenThread takes plain values; a handle it returns is closed
    // before returning, and GetLastError reads this thread's last error.
    unsafe {
        let handle = OpenThread(THREAD_SUSPEND_RESUME, 0, GetCurrentThreadId());
        if handle.is_null() {
            return Err(GetLastError());
        }
        CloseHandle(handle);
    }
    Ok(())
}

#[cfg(windows)]
#[test]
fn on_windows_runtime_threads_refuse_to_be_opened_for_suspending() {
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    // An unprotected thread opens: the default access list lets this user
    // suspend it. Were it refused too (an unusual token), the refusals below
    // would prove nothing.
    let unprotected = std::thread::spawn(open_this_thread_to_suspend)
        .join()
        .unwrap();
    assert_eq!(unprotected, Ok(()), "an unprotected thread opens");
    let runtime = crate::dreamer::runtime::build().unwrap();
    let (worker, blocking) = runtime.block_on(async {
        let worker = tokio::spawn(async { open_this_thread_to_suspend() });
        let blocking = tokio::task::spawn_blocking(open_this_thread_to_suspend);
        (worker.await.unwrap(), blocking.await.unwrap())
    });
    assert_eq!(worker, Err(ERROR_ACCESS_DENIED), "worker thread");
    assert_eq!(blocking, Err(ERROR_ACCESS_DENIED), "blocking-pool thread");
}
