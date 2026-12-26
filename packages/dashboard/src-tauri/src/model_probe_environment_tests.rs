use super::*;
use crate::test_bin::write_test_executable;
use tokio::sync::OnceCell;

const TEST_LIMITS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

async fn capture(shell: &Path, cwd: &Path) -> Result<ProbeEnvironment, ()> {
    read_login_shell_environment(
        &OnceCell::new(),
        Some(shell.as_os_str()),
        Some(cwd),
        TEST_LIMITS,
    )
    .await
}

async fn list(
    cwd: &Path,
    bin: &Path,
    env: &Result<ProbeEnvironment, ()>,
) -> Result<(OpencodeCatalog, Option<OpencodeCatalog>), String> {
    let enrichment = OpencodeEnrichment::default();
    let (catalog, id) = discover_opencode_catalog(
        &enrichment,
        cwd.to_owned(),
        vec![bin.to_str().unwrap().to_owned()],
        env,
    )
    .await?;
    let extra = match id {
        Some(id) => enrichment.take(&id).await,
        None => None,
    };
    Ok((catalog, extra))
}

#[tokio::test]
async fn opencode_catalog_direct_and_enrichment_use_login_shell_environment() {
    let cwd = tempfile::tempdir().unwrap();
    let shell = write_test_executable(
        "login-shell",
        r#"#!/bin/sh
export MC_PROBE_KEY='fixture-only' PATH="$PWD/probe-bin:/usr/bin:/bin" APPDIR='/shell-export'
opencode() { exit 3; }
eval "$3"
"#,
        "",
    );
    let opencode = write_test_executable(
        "opencode",
        r#"#!/bin/sh
[ "$MC_PROBE_KEY" = fixture-only ] || exit 1
[ "${PATH%%:*}" = "$PWD/probe-bin" ] || exit 1
[ "$APPDIR" = /shell-export ] || exit 1
case "$1:$2" in
  --version:) printf '2.6.7\n' ;;
  models:--verbose) exit 2 ;;
  models:) printf 'fixture/model\n' ;;
  api:model.list) printf '%s\n' '{"data":[{"providerID":"fixture","id":"model","variants":[{"id":"enriched"}]}]}' ;;
  *) exit 3 ;;
esac
"#,
        "",
    );
    let env = capture(&shell, cwd.path()).await;
    let (catalog, enriched) = list(cwd.path(), &opencode, &env).await.unwrap();
    assert_eq!(catalog.models, ["fixture/model"]);
    assert_eq!(enriched.unwrap().variants["fixture/model"], ["enriched"]);
}

#[tokio::test]
async fn login_shell_startup_and_shutdown_output_is_not_captured() {
    let cwd = tempfile::tempdir().unwrap();
    let shell = write_test_executable(
        "login-shell",
        r#"#!/bin/sh
printf 'MC_GREETING=fake\000'
export MC_REAL_EXPORT=present
eval "$3" || exit
printf 'MC_GOODBYE=fake\000'
"#,
        "",
    );
    let ProbeEnvironment::LoginShell(env) = capture(&shell, cwd.path()).await.unwrap() else {
        panic!("expected a login shell snapshot");
    };
    assert!(env.vars.contains_key(OsStr::new("MC_REAL_EXPORT")));
    assert!(!env.vars.contains_key(OsStr::new("MC_GREETING")));
    assert!(!env.vars.contains_key(OsStr::new("MC_GOODBYE")));
}

#[tokio::test]
async fn login_shell_capture_preserves_multiline_values() {
    let cwd = tempfile::tempdir().unwrap();
    let shell = write_test_executable(
        "login-shell",
        "#!/bin/sh\nexport MC_MULTILINE='first\nsecond=line'\neval \"$3\"\n",
        "",
    );
    let ProbeEnvironment::LoginShell(env) = capture(&shell, cwd.path()).await.unwrap() else {
        panic!("expected a login shell snapshot");
    };
    assert!(env.vars[OsStr::new("MC_MULTILINE")] == "first\nsecond=line");
}

#[tokio::test]
async fn login_shell_capture_retries_after_timeout_with_longer_deadline() {
    let cwd = tempfile::tempdir().unwrap();
    let shell = write_test_executable(
        "login-shell",
        r#"#!/bin/sh
if [ ! -f attempted ]; then
  : > attempted
  exec /bin/sleep 60
fi
/bin/sleep 1
eval "$3"
"#,
        "",
    );
    assert!(read_login_shell_environment(
        &OnceCell::new(),
        Some(shell.as_os_str()),
        Some(cwd.path()),
        [Duration::from_millis(450), Duration::from_secs(5)],
    )
    .await
    .is_ok());
}

#[tokio::test]
async fn login_shell_capture_caches_only_success() {
    let cwd = tempfile::tempdir().unwrap();
    let shell = write_test_executable(
        "login-shell",
        r#"#!/bin/sh
printf 'attempt\n' >> attempts
[ -f ready ] || exit 1
eval "$3"
"#,
        "",
    );
    let cache = OnceCell::new();
    let read = || {
        read_login_shell_environment(
            &cache,
            Some(shell.as_os_str()),
            Some(cwd.path()),
            TEST_LIMITS,
        )
    };
    assert!(read().await.is_err());
    std::fs::write(cwd.path().join("ready"), "").unwrap();
    assert!(read().await.is_ok());
    std::fs::remove_file(cwd.path().join("ready")).unwrap();
    assert!(read().await.is_ok());
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("attempts")).unwrap(),
        "attempt\nattempt\nattempt\n"
    );
}

#[tokio::test]
async fn opencode_catalog_does_not_run_without_login_shell_environment() {
    let cwd = tempfile::tempdir().unwrap();
    let shell = write_test_executable("login-shell", "#!/bin/sh\nexit 1\n", "");
    let opencode = write_test_executable(
        "opencode",
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> opencode-called\nprintf 'fixture/model\\n'\n",
        "",
    );
    let env = capture(&shell, cwd.path()).await;
    assert!(env.is_err());
    let result = list(cwd.path(), &opencode, &env).await;
    assert!(!cwd.path().join("opencode-called").exists());
    assert_eq!(result.unwrap_err(), NO_LOGIN_SHELL_ENVIRONMENT);
}

#[tokio::test]
async fn opencode_catalog_errors_do_not_include_environment_values() {
    let cwd = tempfile::tempdir().unwrap();
    let shell = write_test_executable(
        "login-shell",
        r#"#!/bin/sh
export MC_PROBE_KEY=fixture-not-for-errors
opencode() { return 1; }
if [ ! -f ready ]; then
  printf '%s\n' "$MC_PROBE_KEY"
  printf '%s\n' "$MC_PROBE_KEY" >&2
  exit 1
fi
eval "$3"
"#,
        "",
    );
    let opencode = write_test_executable(
        "opencode",
        "#!/bin/sh\nprintf '%s\\n' \"$MC_PROBE_KEY\"\nprintf '%s\\n' \"$MC_PROBE_KEY\" >&2\nexit 1\n",
        "",
    );
    let failed = capture(&shell, cwd.path()).await;
    let error = list(cwd.path(), &opencode, &failed).await.unwrap_err();
    assert!(!error.contains("fixture-not-for-errors"));

    std::fs::write(cwd.path().join("ready"), "").unwrap();
    let captured = capture(&shell, cwd.path()).await;
    assert!(captured.is_ok());
    let error = list(cwd.path(), &opencode, &captured).await.unwrap_err();
    assert!(!error.contains("fixture-not-for-errors"));
    assert!(error.contains("exited with"));
}

#[test]
fn login_shell_does_not_inherit_dashboard_launchers_environment() {
    let mut vars: BTreeMap<OsString, OsString> = [
        ("XPC_SERVICE_NAME", "com.example.dashboard"),
        ("APPDIR", "/tmp/dashboard-mount"),
        ("APPIMAGE", "/apps/dashboard.AppImage"),
        ("ARGV0", "/apps/dashboard.AppImage"),
        ("OWD", "/home/test"),
        ("GDK_BACKEND", "x11"),
        (
            "GSETTINGS_SCHEMA_DIR",
            "/tmp/dashboard-mount/usr/share/glib-2.0/schemas",
        ),
        (
            "LD_LIBRARY_PATH",
            "/tmp/dashboard-mount/usr/lib:/usr/local/lib",
        ),
        ("PATH", "/tmp/dashboard-mount/usr/bin:/usr/bin"),
        ("XDG_SESSION_TYPE", "wayland"),
    ]
    .map(|(key, value)| (key.into(), value.into()))
    .into();
    remove_dashboard_markers(&mut vars);
    assert_eq!(
        vars,
        [
            ("LD_LIBRARY_PATH", "/usr/local/lib"),
            ("PATH", "/usr/bin"),
            ("XDG_SESSION_TYPE", "wayland"),
        ]
        .map(|(key, value)| (key.into(), value.into()))
        .into()
    );
}
