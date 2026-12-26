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

/// A test shell runs the command itself. This runs the shells this computer
/// has, because each takes the command and the login option in its own way.
#[tokio::test]
async fn the_shells_of_this_computer_give_their_environment() {
    let home = tempfile::tempdir().unwrap();
    let mut process_env = crate::test_env::EnvGuard::new();
    process_env.set("HOME", home.path());
    process_env.set("MC_SHELL_TEST", "two words\nand a line");
    for shell in [
        "/bin/bash",
        "/bin/zsh",
        "/bin/tcsh",
        "/bin/csh",
        "/usr/bin/fish",
        "/opt/homebrew/bin/fish",
    ]
    .map(Path::new)
    .into_iter()
    .filter(|shell| shell.exists())
    {
        let Ok(ProbeEnvironment::LoginShell(env)) = capture(shell, home.path()).await else {
            panic!("no environment from {}", shell.display());
        };
        assert_eq!(
            env.vars.get(OsStr::new("MC_SHELL_TEST")).unwrap(),
            "two words\nand a line",
            "{}",
            shell.display()
        );
    }
}

/// A container often has no SHELL. The dashboard's environment is then the
/// one the person started it with, so OpenCode is asked with that.
#[tokio::test]
async fn without_a_login_shell_opencode_is_listed_with_the_dashboards_environment() {
    let cwd = tempfile::tempdir().unwrap();
    let opencode = write_test_executable(
        "opencode",
        "#!/bin/sh\n[ \"$1\" = models ] && printf 'fixture/model\\n'\n",
        "",
    );
    for shell in [None, Some(OsStr::new(""))] {
        let env =
            read_login_shell_environment(&OnceCell::new(), shell, Some(cwd.path()), TEST_LIMITS)
                .await;
        assert!(matches!(env, Ok(ProbeEnvironment::DashboardProcess)));
        let (catalog, _) = list(cwd.path(), &opencode, &env).await.unwrap();
        assert_eq!(catalog.models, ["fixture/model"]);
    }
}

#[tokio::test]
async fn login_shell_capture_works_without_and_operator() {
    let cwd = tempfile::tempdir().unwrap();
    let shell = write_test_executable(
        "login-shell",
        r#"#!/bin/sh
case "$3" in *'&&'*) exit 12 ;; esac
export MC_SHELL_WITHOUT_AND=present
eval "$3"
"#,
        "",
    );
    let ProbeEnvironment::LoginShell(env) = capture(&shell, cwd.path()).await.unwrap() else {
        panic!("expected a login shell snapshot");
    };
    assert!(env.vars.contains_key(OsStr::new("MC_SHELL_WITHOUT_AND")));
}

#[tokio::test]
async fn pi_and_omp_list_directly_when_login_shell_snapshot_fails() {
    let cwd = tempfile::tempdir().unwrap();
    let shell = write_test_executable("login-shell", "#!/bin/sh\nexit 1\n", "");
    let opencode = write_test_executable(
        "opencode",
        "#!/bin/sh\nprintf 'opencode/forbidden\\n'\n: > opencode-called\n",
        "",
    );
    let pi = write_test_executable(
        "pi",
        r#"#!/bin/sh
[ "$MC_DASHBOARD_ONLY" = fixture ] && [ -z "${XPC_SERVICE_NAME+x}" ] || exit 1
[ "$*" = '--list-models' ] || exit 2
printf 'pi/fixture\n'
"#,
        "",
    );
    let omp = write_test_executable(
        "omp",
        r#"#!/bin/sh
[ "$MC_DASHBOARD_ONLY" = fixture ] && [ -z "${XPC_SERVICE_NAME+x}" ] || exit 1
[ "$*" = 'models --json' ] || exit 2
printf '%s\n' '{"models":[{"selector":"omp/fixture"}]}'
"#,
        "",
    );
    let mut process_env = crate::test_env::EnvGuard::new();
    process_env.set("MC_DASHBOARD_ONLY", "fixture");
    process_env.set("XPC_SERVICE_NAME", "com.example.dashboard");
    let env = capture(&shell, cwd.path()).await;
    assert!(env.is_err());

    let catalog = load_model_catalogs_with(
        &OpencodeEnrichment::default(),
        Some(cwd.path().to_owned()),
        &env,
        vec![opencode.to_str().unwrap().to_owned()],
        vec![pi.to_str().unwrap().to_owned()],
        vec![omp.to_str().unwrap().to_owned()],
    )
    .await;
    assert_eq!(catalog.pi, ["pi/fixture"]);
    assert_eq!(catalog.omp, ["omp/fixture"]);
    assert!(catalog.opencode.is_empty());
    assert_eq!(
        catalog.opencode_error.as_deref(),
        Some(NO_LOGIN_SHELL_ENVIRONMENT)
    );
    assert!(!cwd.path().join("opencode-called").exists());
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
