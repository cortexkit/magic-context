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
//! - a multi-thread runtime also sets the stack of its threads
//!   (`thread_protection::RUNTIME_THREAD_STACK`);
//! - a standard-library thread (`thread::spawn`, `thread::Builder::new()`
//!   and its `.spawn`, and any `.spawn` given a closure, as scoped threads
//!   are) runs a closure whose first statement calls `thread_protection`;
//! - `main` calls `thread_protection::protect_current_thread` before any work
//!   other than installing the process-wide TLS provider.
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
            if builder == "new_multi_thread()" && !chain.contains(".thread_stack_size(") {
                found.unprotected.push(format!(
                    "{}: runtime built without thread_stack_size(thread_protection::RUNTIME_THREAD_STACK)",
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

/// Whether `main` protects the main thread before doing anything except
/// selecting the process-wide TLS provider, which starts no threads.
fn main_protects_first(source: &str) -> bool {
    let Some(at) = source.find("fn main(") else {
        return false;
    };
    let body = &source[at..];
    let Some(open) = body.find('{') else {
        return false;
    };
    let body = body[open + 1..].trim_start();
    let body = body
        .strip_prefix("let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();")
        .unwrap_or(body);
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
                "{relative}: main runs work before thread_protection::protect_current_thread()"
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
        .thread_stack_size(crate::thread_protection::RUNTIME_THREAD_STACK)
        .on_thread_start(crate::thread_protection::runtime_thread_start)
        .enable_all()
        .build();
}
fn small() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .on_thread_start(crate::thread_protection::runtime_thread_start)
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
    assert_eq!((found.runtimes, found.threads), (4, 5), "{found:?}");
    assert_eq!(
        found.unprotected,
        [
            "10: runtime built without thread_stack_size(thread_protection::RUNTIME_THREAD_STACK)",
            "15: runtime built without on_thread_start(thread_protection::runtime_thread_start)",
            "18: Runtime::new() cannot register the thread protection hook; use a Builder",
            "33: std thread whose first statement does not call thread_protection",
            "37: std thread whose first statement does not call thread_protection",
            "39: std thread whose first statement does not call thread_protection",
        ],
    );
    assert!(main_protects_first(
        "fn main() {\n    if let Err(error) = x::thread_protection::protect_current_thread() {\n        return;\n    }\n}"
    ));
    assert!(main_protects_first(
        "fn main() {\n    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();\n    x::thread_protection::protect_current_thread();\n}"
    ));
    assert!(!main_protects_first(
        "fn main() {\n    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();\n    work();\n    x::thread_protection::protect_current_thread();\n}"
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
#[allow(unsafe_code)]
fn disable_debug_privilege() -> std::io::Result<&'static str> {
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_NOT_ALL_ASSIGNED, ERROR_SUCCESS, LUID,
    };
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let name: Vec<u16> = "SeDebugPrivilege\0".encode_utf16().collect();
    let mut luid = LUID::default();
    // SAFETY: name is NUL terminated and luid is writable.
    if unsafe { LookupPrivilegeValueW(null_mut(), name.as_ptr(), &mut luid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut token = null_mut();
    // SAFETY: the process pseudo-handle is valid and token is writable.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken returned a live handle owned by this test.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let change = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: 0,
        }],
    };
    let mut previous = TOKEN_PRIVILEGES::default();
    let mut previous_bytes = 0;
    // SAFETY: the input specifies one privilege; the output fits one entry,
    // and previous_bytes is writable.
    let adjusted = unsafe {
        AdjustTokenPrivileges(
            token.as_raw_handle(),
            0,
            &change,
            size_of::<TOKEN_PRIVILEGES>() as u32,
            &mut previous,
            &mut previous_bytes,
        )
    };
    // SAFETY: read the status before another call can overwrite it. A token
    // without SeDebugPrivilege reports NOT_ALL_ASSIGNED even on success.
    let error = unsafe { GetLastError() };
    match (adjusted != 0, error) {
        (true, ERROR_NOT_ALL_ASSIGNED) => Ok("absent"),
        (true, ERROR_SUCCESS)
            if previous.PrivilegeCount == 1
                && previous.Privileges[0].Attributes & SE_PRIVILEGE_ENABLED != 0 =>
        {
            Ok("enabled")
        }
        (true, ERROR_SUCCESS) => Ok("disabled"),
        _ => Err(io::Error::from_raw_os_error(error as i32)),
    }
}

#[cfg(windows)]
#[test]
fn on_windows_runtime_threads_refuse_to_be_opened_for_suspending() {
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    const CHILD: &str = "MC_THREAD_PROTECTION_TEST_CHILD";
    const TEST: &str =
        "thread_protection_tests::on_windows_runtime_threads_refuse_to_be_opened_for_suspending";

    // OpenThread ignores the thread's access list with SeDebugPrivilege
    // enabled. Change only a dedicated test process's token, not the one
    // other tests use.
    if std::env::var_os(CHILD).is_none() {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .expect("run the Windows thread access probe");
        let stdout = String::from_utf8_lossy(&child.stdout);
        let stderr = String::from_utf8_lossy(&child.stderr);
        assert!(
            child.status.success() && stdout.contains("1 passed"),
            "Windows thread access probe: {}\n{stdout}\n{stderr}",
            child.status
        );
        print!("{stdout}");
        return;
    }
    let debug = disable_debug_privilege().expect("disable SeDebugPrivilege in the probe");
    println!("SeDebugPrivilege before disabling: {debug}");

    // Without this control, a token denied access to even an unprotected
    // thread could make both protection checks pass for the wrong reason.
    let unprotected = std::thread::spawn(open_this_thread_to_suspend)
        .join()
        .unwrap();
    println!("unprotected thread: {unprotected:?}");
    assert_eq!(unprotected, Ok(()), "an unprotected thread opens");

    let caller = std::thread::current().id();
    let probe = || {
        (
            std::thread::current().id(),
            calls_on_this_thread(),
            open_this_thread_to_suspend(),
        )
    };
    let runtime = crate::dreamer::runtime::build().unwrap();
    let ((worker_id, worker_calls, worker), (blocking_id, blocking_calls, blocking)) = runtime
        .block_on(async {
            let worker = tokio::spawn(async move { probe() });
            let blocking = tokio::task::spawn_blocking(probe);
            (worker.await.unwrap(), blocking.await.unwrap())
        });
    println!("block_on caller: {caller:?}; worker: {worker_id:?}, {worker_calls} calls, {worker:?}; blocking: {blocking_id:?}, {blocking_calls} calls, {blocking:?}");
    assert_ne!(worker_id, caller);
    assert_ne!(blocking_id, caller);
    assert_ne!(worker_id, blocking_id);
    assert_eq!(worker, Err(ERROR_ACCESS_DENIED), "worker thread");
    assert_eq!(blocking, Err(ERROR_ACCESS_DENIED), "blocking-pool thread");
    assert_eq!((worker_calls, blocking_calls), (1, 1));
}
