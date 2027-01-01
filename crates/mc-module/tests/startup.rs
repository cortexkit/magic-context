//! Production startup uses only the disposable homes provided by these tests.

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn command(root: &Path) -> Command {
    command_with_binary(root, env!("CARGO_BIN_EXE_ck-mc"))
}

fn command_with_binary(root: &Path, binary: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(binary);
    for name in [
        "MAGIC_CONTEXT_DB",
        "MAGIC_CONTEXT_SESSIONS_STORE",
        "MAGIC_CONTEXT_TEST_DATA_DIR",
        "MAGIC_CONTEXT_STORAGE_DIR",
        "SUBC_MODULE_ID",
        "SUBC_LAUNCH_NONCE",
        "SUBC_LAUNCH_NONCE_FD",
    ] {
        command.env_remove(name);
    }
    command
        .env("HOME", root.join("home"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CACHE_HOME", root.join("cache"));
    command
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn manifest_probe(root: &Path) -> Command {
    let mut probe = Command::new(env!("CARGO_BIN_EXE_ck-mc"));
    probe
        .env_clear()
        .current_dir(root)
        .arg("--manifest")
        .stdin(Stdio::null());
    probe
}

fn offline_manifest(output: Output) -> serde_json::Value {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let manifest: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let _: subc_protocol::manifest::ModuleManifest =
        serde_json::from_value(manifest.clone()).unwrap();
    assert!(manifest["provenance"].get("launch_nonce_source").is_none());
    manifest
}

#[test]
fn manifest_probe_works_without_a_connection_or_a_home() {
    let root = tempfile::tempdir().unwrap();
    let expected = offline_manifest(manifest_probe(root.path()).output().unwrap());
    assert_eq!(expected["module_id"], mc_module::MODULE_ID);
    // Neither malformed launch information nor a stale transport name is
    // relevant to an offline manifest, even when it records a build commit.
    let stale = offline_manifest(
        manifest_probe(root.path())
            .env("SUBC_LAUNCH_NONCE", "stale-nonce")
            .env("SUBC_LAUNCH_NONCE_FD", "invalid descriptor spec")
            .env("SUBC_LAUNCH_NONCE_PIPE", "not a launch pipe")
            .env("SUBC_LAUNCH_NONCE_PIPE_FALLBACK", "env")
            .output()
            .unwrap(),
    );
    assert_eq!(stale, expected);
    assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
}

#[test]
fn manifest_probe_declares_embedding_provider_grants_and_preserves_callosum() {
    let root = tempfile::tempdir().unwrap();
    let manifest = offline_manifest(manifest_probe(root.path()).output().unwrap());
    let declarations = &manifest["provider_declarations"];
    assert_eq!(
        declarations["claustrum"],
        serde_json::json!({"v": 1, "grants": [
            {"category": "embedding-provider", "operation": "list"},
            {"category": "embedding-provider", "operation": "read"}
        ]}),
        "ck-mc --manifest must declare the exact Claustrum embedding-provider grants"
    );
    let phone_contract: serde_json::Value = serde_json::from_str(include_str!(
        "../testdata/phone-declaration-magic-context.json"
    ))
    .unwrap();
    assert_eq!(
        declarations["callosum"], phone_contract["provider_declarations"]["callosum"],
        "adding vault grants must not change the Connected Devices declaration"
    );
    assert_eq!(declarations.as_object().unwrap().len(), 2);
}

// Unix passes the launch nonce as an inherited pipe descriptor. Hold another
// reader on the same pipe to observe whether the child consumes any bytes.
#[cfg(unix)]
#[test]
fn manifest_probe_does_not_consume_an_inherited_nonce_pipe() {
    use std::io::{Read, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::MetadataExt;

    let root = tempfile::tempdir().unwrap();
    for kind in ["valid", "stale", "invalid"] {
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"fixture launch nonce").unwrap();
        drop(writer);
        let mut reader = std::fs::File::from(OwnedFd::from(reader));
        let inode = reader.metadata().unwrap().ino();
        let handoff = match kind {
            "valid" => format!("0:{inode}"),
            "stale" => format!("0:{}", inode ^ 1),
            _ => "invalid descriptor spec".into(),
        };
        offline_manifest(
            manifest_probe(root.path())
                .stdin(Stdio::from(reader.try_clone().unwrap()))
                .env("SUBC_LAUNCH_NONCE_FD", handoff)
                .env("SUBC_LAUNCH_NONCE", "unused environment nonce")
                .output()
                .unwrap(),
        );
        let mut remaining = Vec::new();
        reader.read_to_end(&mut remaining).unwrap();
        assert_eq!(remaining, b"fixture launch nonce", "{kind} handoff");
    }
    assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
}

fn startup_logs(path: &Path) -> String {
    if let Ok(entries) = std::fs::read_dir(path) {
        entries
            .filter_map(Result::ok)
            .map(|entry| startup_logs(&entry.path()))
            .collect::<Vec<_>>()
            .join("\n")
    } else if path.extension().is_some_and(|ext| ext == "log") {
        std::fs::read_to_string(path).unwrap_or_default()
    } else {
        String::new()
    }
}

#[test]
fn probes_need_no_connection_and_create_no_files() {
    let root = tempfile::tempdir().unwrap();
    for probe in ["--version", "--print-fences", "--print-store-needs"] {
        let output = command(root.path()).arg(probe).output().unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        let line = String::from_utf8(output.stdout).unwrap();
        if probe == "--version" {
            assert_eq!(line, format!("{}\n", mc_module::version_line()));
        } else if probe == "--print-store-needs" {
            assert_eq!(line, "mc.db=124 sessions.db=9\n");
        } else {
            assert_eq!(
                line,
                format!(
                    "mc.db={} sessions.db={}\n",
                    mc_module::context_db::SCHEMA_VERSION,
                    mc_module::store::SCHEMA_VERSION
                )
            );
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
    let templates = command(root.path())
        .arg("--print-templates")
        .output()
        .unwrap();
    // scripts/place-ck-mc.sh adds --version so older engines that lack the
    // template probe print the version instead of opening the stores.
    let with_fallback = command(root.path())
        .args(["--print-templates", "--version"])
        .output()
        .unwrap();
    assert!(templates.status.success(), "{templates:?}");
    assert!(!templates.stdout.is_empty());
    assert_eq!(with_fallback.status, templates.status);
    assert_eq!(with_fallback.stdout, templates.stdout);
    assert_eq!(with_fallback.stderr, templates.stderr);
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn manifest_probe_matches_the_registration_hello() {
    use std::time::Duration;

    // This peer stops at HELLO, before any daemon settings or routes are
    // available. Capture the full manifest so the offline probe can be
    // compared to exactly what leaves the module.
    const HANG_GUARD: Duration = Duration::from_secs(60);
    let phone_contract: serde_json::Value = serde_json::from_str(include_str!(
        "../testdata/phone-declaration-magic-context.json"
    ))
    .unwrap();
    for (enabled, module_id) in [("0", "manifest-test-module"), ("1", " ")] {
        let root = tempfile::tempdir().unwrap();
        let expected = offline_manifest(
            manifest_probe(root.path())
                .env(mc_module::agent_data::ENV, enabled)
                .env(subc_protocol::SUBC_MODULE_ID_ENV, module_id)
                .env(subc_protocol::SUBC_LAUNCH_NONCE_ENV, "test-launch-nonce")
                .output()
                .unwrap(),
        );
        assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
        assert_eq!(
            expected["module_id"],
            if module_id.trim().is_empty() {
                mc_module::MODULE_ID
            } else {
                module_id
            }
        );
        let claims = expected["capabilities"]["provides"].as_array().unwrap();
        assert!(claims
            .iter()
            .any(|claim| claim == "ck-catalog-consumer-check-replaces/v1"));
        let moves_on = if mc_module::agent_data::ENV_HONOURED {
            enabled == "1"
        } else {
            mc_module::agent_data::FEATURE
        };
        assert_eq!(
            claims
                .iter()
                .any(|claim| claim == cortexkit_role_agent_data::PROVIDES),
            moves_on
        );
        assert_eq!(
            expected["provides"]
                .as_array()
                .unwrap()
                .iter()
                .any(|role| role["service_id"] == cortexkit_role_agent_data::SERVICE_ID),
            moves_on
        );

        let (listener, connection, path) = test_listener(root.path()).await;
        let mut serve = command(root.path());
        serve
            .current_dir(root.path())
            .env(mc_module::agent_data::ENV, enabled)
            .env(subc_protocol::SUBC_MODULE_ID_ENV, module_id)
            .env(subc_protocol::SUBC_LAUNCH_NONCE_ENV, "test-launch-nonce")
            .arg("--subc")
            .arg(path)
            .arg("--manifest")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let child = tokio::process::Command::from(serve)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut child_wait = Box::pin(child.wait_with_output());
        let hello = async {
            let (mut peer, _) = listener.accept().await.unwrap();
            subc_transport::authenticate_server(
                &mut peer,
                &connection.key,
                &connection.daemon_id,
                &connection.daemon_ver,
                HANG_GUARD,
            )
            .await
            .unwrap();
            subc_transport::read_frame(&mut peer)
                .await
                .unwrap()
                .expect("module sends HELLO")
        };
        let frame = tokio::select! {
            frame = tokio::time::timeout(HANG_GUARD, hello) => frame.expect("module reaches HELLO"),
            output = &mut child_wait => panic!("module exited before HELLO: {:?}", output.unwrap()),
        };
        assert_eq!(frame.header.ty, subc_protocol::FrameType::Hello);
        let mut body: serde_json::Value = serde_json::from_slice(&frame.body).unwrap();
        subc_protocol::manifest::validate_hello_provider_declarations(&body)
            .expect("the declaration passes the protocol's HELLO checks");
        let mut actual = body["manifest"].take();
        assert_eq!(
            actual["provider_declarations"]["callosum"],
            phone_contract["provider_declarations"]["callosum"],
            "the wire's Callosum declaration matches the Connected Devices contract"
        );
        assert_eq!(
            actual["operation_delivery"], phone_contract["operation_delivery"],
            "the wire manifest declares delivery for the Connected Devices watch"
        );
        assert_eq!(
            actual["hosts_third_party_code"], phone_contract["hosts_third_party_code"],
            "the wire manifest explicitly declares that ck-mc does not host third-party code"
        );
        if let Some(provenance) = actual["provenance"].as_object_mut() {
            assert_eq!(provenance.remove("launch_nonce_source"), Some("env".into()));
        }
        assert_eq!(actual, expected, "MAGIC_CONTEXT_AGENT_DATA={enabled}");
    }
}

async fn test_listener(
    root: &Path,
) -> (
    tokio::net::TcpListener,
    subc_transport::connection_file::ConnectionInfo,
    std::path::PathBuf,
) {
    use subc_transport::connection_file::{self, ConnectionInfo, Endpoint};
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let connection = ConnectionInfo {
        schema: connection_file::SCHEMA_VERSION,
        wire_version: Some(subc_protocol::PROTOCOL_VERSION),
        endpoints: vec![Endpoint {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        }],
        key: vec![0x42; connection_file::KEY_LEN],
        daemon_id: [0x61; connection_file::DAEMON_ID_LEN],
        pid: std::process::id(),
        daemon_ver: "0.0.0".into(),
    };
    // With a group-writable umask the writer would refuse this folder.
    mc_module::private_permissions::tighten_tree(root);
    let path = root.join("connection.json");
    connection_file::write_atomic(&path, &connection).unwrap();
    (listener, connection, path)
}

#[tokio::test]
async fn startup_drains_damaged_store_cleanly() {
    use std::time::{Duration, SystemTime};
    use subc_protocol::{Flags, Frame, FrameType, Priority, PROTOCOL_VERSION};
    use subc_transport::{authenticate_server, read_frame, write_frame};

    let root = tempfile::tempdir().unwrap();
    let context = root.path().join("mc.db");
    std::fs::write(&context, b"not SQLite").unwrap();
    let (listener, connection, path) = test_listener(root.path()).await;
    let mut serve = command(root.path());
    serve
        .env("MAGIC_CONTEXT_DB", context)
        .arg("--subc")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let child = tokio::process::Command::from(serve)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut child_wait = Box::pin(child.wait_with_output());
    let deadline = Duration::from_secs(60);
    let (mut peer, hello) = tokio::select! {
        result = tokio::time::timeout(deadline, async {
            let (mut peer, _) = listener.accept().await.unwrap();
            authenticate_server(&mut peer, &connection.key, &connection.daemon_id, &connection.daemon_ver, deadline).await.unwrap();
            let hello = read_frame(&mut peer).await.unwrap().expect("module sends HELLO");
            (peer, hello)
        }) => result.expect("the damaged module still reaches HELLO"),
        output = &mut child_wait => panic!("the damaged module exited before registration: {:?}", output.unwrap()),
    };
    assert_eq!(hello.header.ty, FrameType::Hello);
    let body: serde_json::Value = serde_json::from_slice(&hello.body).unwrap();
    // It takes calls at once: `ck restore` asks it what a backup would replace.
    // A manifest names `ready` only to say no.
    assert_ne!(body["manifest"]["ready"], false);

    let frame = |ty, corr, body| {
        Frame::build(
            ty,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            corr,
            body,
        )
        .unwrap()
    };
    let ack = serde_json::json!({"negotiated_ver": PROTOCOL_VERSION, "subc_ops": [], "subc_capabilities": []});
    write_frame(
        &mut peer,
        &frame(
            FrameType::HelloAck,
            hello.header.corr,
            serde_json::to_vec(&ack).unwrap(),
        ),
    )
    .await
    .unwrap();
    let deadline_ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis()
        + 2000;
    let push = serde_json::json!({"op":"module.draining", "reason":"daemon_shutdown", "deadline_ms": deadline_ms});
    write_frame(
        &mut peer,
        &frame(FrameType::Push, 0, serde_json::to_vec(&push).unwrap()),
    )
    .await
    .unwrap();
    write_frame(&mut peer, &frame(FrameType::Goodbye, 0, vec![]))
        .await
        .unwrap();
    let output = tokio::time::timeout(deadline, child_wait)
        .await
        .expect("the module ends after the drain")
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
}

#[test]
fn move_in_refuses_a_missing_context_db() {
    let root = tempfile::tempdir().unwrap();
    let output = command(root.path()).arg("move-in").output().unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("Magic Context has no mc.db. Start ck-mc once on this build"),
        "{}",
        stderr(&output)
    );
    assert!(!root
        .path()
        .join("data/cortexkit/magic-context/mc.db")
        .exists());
}

/// From 0.50 the module owns the store: a machine without one gets a new one
/// at the module's schema version when ck-mc starts.
#[test]
fn startup_creates_a_missing_context_db() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data/cortexkit/magic-context");
    // The missing connection ends startup after the stores are ready.
    let output = command(root.path())
        .args([
            "--subc",
            "missing-connection.json",
            "--extra-launch-arg",
            "value",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let store = rusqlite::Connection::open(data.join("mc.db")).unwrap();
    let version: i64 = store
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(
        version,
        i64::from(mc_module::context_db::SCHEMA_VERSION),
        "{}",
        stderr(&output)
    );
}

#[test]
fn startup_opens_default_stores_writes_catalog_and_leaves_rollback_store_alone() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data/cortexkit/magic-context");
    std::fs::create_dir_all(&data).unwrap();
    drop(mc_module::context_db::ContextDb::create_for_tests(&data.join("mc.db")).unwrap());
    std::fs::write(data.join("store.db"), b"rollback bytes").unwrap();
    // The missing connection ends startup after stores and the descriptor are ready.
    let output = command(root.path())
        .args(["--subc", "missing-connection.json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(data.join("sessions.db").exists(), "{}", stderr(&output));
    assert_eq!(
        std::fs::read(data.join("store.db")).unwrap(),
        b"rollback bytes"
    );
    assert_eq!(
        std::fs::read(data.join("engram-catalog.json")).unwrap(),
        mc_module::engram_catalog::catalog_bytes()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(data.join("sessions.db"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    assert!(
        startup_logs(root.path()).contains("logger initialized"),
        "logger must write startup events inside the isolated root"
    );
}

fn start_through_store_open(root: &Path) {
    let output = command(root)
        .arg("--subc")
        .arg(root.join("missing-connection.json"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("ConnectionFile"),
        "{}",
        stderr(&output)
    );
}

fn assert_startup_refused(root: &Path, context: &Path, needle: &str) {
    let output = command(root)
        .env("MAGIC_CONTEXT_DB", context)
        .arg("--subc")
        .arg(root.join("missing-connection.json"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = stderr(&output);
    assert!(error.contains(needle), "{error}");
    assert!(
        !error.contains("ConnectionFile"),
        "registration was attempted: {error}"
    );
}

#[test]
fn startup_refuses_too_new_and_ordinary_sql_errors_before_registration() {
    use mc_module::context_db::{ContextDb, SCHEMA_VERSION};
    let root = tempfile::tempdir().unwrap();
    let context = root.path().join("mc.db");
    drop(ContextDb::create(&context).unwrap());
    let conn = rusqlite::Connection::open(&context).unwrap();
    conn.execute(
        "UPDATE schema_migrations SET version = ?1 WHERE version = ?2",
        [SCHEMA_VERSION + 1, SCHEMA_VERSION],
    )
    .unwrap();
    conn.execute(
        "UPDATE cortexkit_schema_needed SET version = ?1",
        [SCHEMA_VERSION + 1],
    )
    .unwrap();
    drop(conn);
    assert_startup_refused(root.path(), &context, "this ck-mc reads version");

    // Promise SQLite that step 127, which creates tables, and the steps after
    // it have not run, but leave its tables in place. The ordinary
    // duplicate-table error is not corruption.
    let conn = rusqlite::Connection::open(&context).unwrap();
    conn.execute("DELETE FROM schema_migrations WHERE version >= 127", [])
        .unwrap();
    drop(conn);
    assert_startup_refused(root.path(), &context, "already exists");
}

#[test]
fn startup_takes_a_store_that_another_program_holds_for_busy_not_for_damaged() {
    let root = tempfile::tempdir().unwrap();
    let context = root.path().join("mc.db");
    drop(mc_module::context_db::ContextDb::create(&context).unwrap());
    let other = rusqlite::Connection::open(&context).unwrap();
    other
        .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
        .unwrap();
    assert_startup_refused(root.path(), &context, "database is locked");
}

/// A file size limit of zero stands in for a full disk: SQLite fails at the
/// same write, and files can still be removed.
#[cfg(unix)]
#[test]
fn a_start_without_room_first_removes_the_copy_of_a_killed_import() {
    let root = tempfile::tempdir().unwrap();
    let context = root.path().join("mc.db");
    drop(mc_module::context_db::ContextDb::create(&context).unwrap());
    drop(mc_module::store::Store::open(&root.path().join("sessions.db")).unwrap());
    let (_, prefix) = mc_base::snapshot_paths::location(&context).unwrap();
    let copy = root.path().join(format!("{prefix}0123456789abcdef.db"));
    std::fs::write(&copy, b"a copy of the old database").unwrap();
    let output = command_with_binary(root.path(), "/bin/sh")
        .env("MAGIC_CONTEXT_DB", &context)
        .args(["-c", "trap '' XFSZ; ulimit -f 0; exec \"$0\" --subc \"$1\""])
        .arg(env!("CARGO_BIN_EXE_ck-mc"))
        .arg(root.path().join("missing-connection.json"))
        .output()
        .unwrap();
    let error = stderr(&output);
    assert!(
        !error.contains("ConnectionFile"),
        "the store was opened without room: {error}"
    );
    assert!(!copy.exists(), "{error}");
}

#[test]
fn clean_local_model_takes_the_plugins_folder_whatever_the_modules_database_is() {
    let root = tempfile::tempdir().unwrap();
    let plugin = root.path().join("plugin");
    std::fs::create_dir_all(plugin.join("models/maker")).unwrap();
    std::fs::write(plugin.join("models/maker/model.onnx"), b"a model").unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(project.join("models")).unwrap();
    let design = project.join("models/design.obj");
    std::fs::write(&design, b"a design").unwrap();
    for name in ["context.db", "mc.db"] {
        let output = command(root.path())
            .env("MAGIC_CONTEXT_STORAGE_DIR", &plugin)
            .env("MAGIC_CONTEXT_DB", project.join(name))
            .args(["clean-local-model", "--yes", "--json"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{name}: {output:?}");
        assert!(design.is_file(), "{name}: {output:?}");
        assert!(!plugin.join("models").exists(), "{name}: {output:?}");
    }
}

#[cfg(unix)]
#[test]
fn startup_refuses_a_store_without_read_access_before_registration() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let context = root.path().join("mc.db");
    drop(mc_module::context_db::ContextDb::create(&context).unwrap());
    std::fs::set_permissions(&context, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&context).is_err() {
        assert_startup_refused(root.path(), &context, "unable to open database file");
    }
    // A privileged test process may be able to read a mode-zero file.
    std::fs::set_permissions(&context, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn needed_missing_or_unreadable_marks_leave_ahead_stores_untouched() {
    use mc_module::{context_db::ContextDb, store::Store};
    use rusqlite::Connection;

    let root = tempfile::tempdir().unwrap();
    let context = root.path().join("mc.db");
    let sessions = root.path().join("sessions.db");
    drop(ContextDb::create(&context).unwrap());
    drop(Store::open(&sessions).unwrap());
    Connection::open(&context).unwrap().execute(
        "INSERT INTO schema_migrations(version, description, applied_at) VALUES (?1, 'future', 0)",
        [mc_module::context_db::SCHEMA_VERSION + 1],
    ).unwrap();
    Connection::open(&sessions)
        .unwrap()
        .pragma_update(None, "user_version", mc_module::store::SCHEMA_VERSION + 1)
        .unwrap();

    assert!(ContextDb::open_for_move(&context)
        .err()
        .unwrap()
        .contains("this ck-mc reads version"));
    assert!(Store::open_for_move(&sessions)
        .err()
        .unwrap()
        .contains("store_too_new:"));

    for sql in [
        "UPDATE cortexkit_schema_needed SET version = 1000",
        "UPDATE cortexkit_schema_needed SET version = 'unknown'",
        "DELETE FROM cortexkit_schema_needed",
        "DROP TABLE cortexkit_schema_needed",
    ] {
        for path in [&context, &sessions] {
            Connection::open(path).unwrap().execute_batch(sql).unwrap();
        }
        let before = [&context, &sessions].map(|path| std::fs::read(path).unwrap());
        let error = ContextDb::open(&context).err().unwrap();
        assert!(error.contains("this ck-mc reads version"), "{error}");
        let error = Store::open(&sessions).err().unwrap();
        assert!(error.contains("store_too_new:"), "{error}");
        assert_eq!(
            [&context, &sessions].map(|path| std::fs::read(path).unwrap()),
            before
        );
    }
}

#[test]
#[ignore = "requires MC_PRE_MARK_CK_MC_BIN, a released ck-mc with mc.db 123 and sessions.db 8"]
fn a_released_pre_mark_binary_creates_stores_and_refuses_them_after_migration() {
    use rusqlite::Connection;

    let root = tempfile::tempdir().unwrap();
    let binary = std::env::var_os("MC_PRE_MARK_CK_MC_BIN").unwrap();
    let old = || command_with_binary(root.path(), &binary);
    let fences = old().arg("--print-fences").output().unwrap();
    assert!(fences.status.success(), "{fences:?}");
    assert_eq!(fences.stdout, b"mc.db=123 sessions.db=8\n");

    let start_old = || {
        old()
            .args(["--subc", "missing-connection.json"])
            .output()
            .unwrap()
    };
    let output = start_old();
    assert!(stderr(&output).contains("ConnectionFile"), "{output:?}");
    let data = root.path().join("data/cortexkit/magic-context");
    let context = data.join("mc.db");
    let sessions = data.join("sessions.db");
    start_through_store_open(root.path());

    for (path, found, namespace, needed) in [
        (
            &context,
            "SELECT MAX(version) FROM schema_migrations",
            "context",
            125,
        ),
        (&sessions, "PRAGMA user_version", "sessions", 9),
    ] {
        let conn = Connection::open(path).unwrap();
        assert_eq!(
            conn.query_row(found, [], |row| row.get::<_, u32>(0))
                .unwrap(),
            needed
        );
        let mark = conn
            .query_row(
                "SELECT version FROM cortexkit_schema_needed WHERE namespace = ?1",
                [namespace],
                |row| row.get::<_, u32>(0),
            )
            .unwrap();
        assert_eq!(mark, needed);
    }

    let unchanged = |expected: &str| {
        let before = [&context, &sessions].map(|path| std::fs::read(path).unwrap());
        let output = start_old();
        assert!(!output.status.success(), "{output:?}");
        assert!(stderr(&output).contains(expected), "{output:?}");
        assert_eq!(
            [&context, &sessions].map(|path| std::fs::read(path).unwrap()),
            before
        );
    };
    unchanged("schema version 126; this ck-mc reads version 123");
    mc_module::context_db::rewind_126_for_tests(&context);
    mc_module::context_db::rollback_context_125(&context).unwrap();
    mc_module::context_db::rollback_context_124(&context).unwrap();
    unchanged("has schema version 9; this ck-mc supports 8");
}

#[test]
fn startup_leaves_plugin_main_and_wal_unchanged_under_a_writer() {
    use rusqlite::Connection;
    use sha2::{Digest, Sha256};

    for version in [95, 105] {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data/cortexkit/magic-context");
        std::fs::create_dir_all(&data).unwrap();
        let old = data.join("context.db");
        let wal = data.join("context.db-wal");
        let conn = Connection::open(&old).unwrap();
        // The committed version and row are in the WAL. Keep a second write
        // uncommitted throughout startup, so a write-mode probe can't pass.
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY);
            CREATE TABLE witness(value TEXT);
            INSERT INTO witness VALUES ('plugin data');",
        )
        .unwrap();
        conn.execute("INSERT INTO schema_migrations VALUES (?1)", [version])
            .unwrap();
        conn.execute_batch("BEGIN IMMEDIATE; INSERT INTO witness VALUES ('in flight');")
            .unwrap();
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);
        let hashes = || [&old, &wal].map(|path| Sha256::digest(std::fs::read(path).unwrap()));
        let before = hashes();

        start_through_store_open(root.path());

        assert_eq!(hashes(), before, "plugin schema {version}");
        assert!(
            !conn.is_autocommit(),
            "the plugin's write transaction is still open"
        );
        let mc = Connection::open(data.join("mc.db")).unwrap();
        let found: u32 = mc
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(found, mc_module::context_db::SCHEMA_VERSION);
        assert!(mc.prepare("SELECT value FROM witness").is_err());
    }
}

#[test]
fn startup_does_not_create_a_wal_for_a_closed_plugin_store() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data/cortexkit/magic-context");
    std::fs::create_dir_all(&data).unwrap();
    let old = data.join("context.db");
    let conn = rusqlite::Connection::open(&old).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
        CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY);
        INSERT INTO schema_migrations VALUES (95);",
    )
    .unwrap();
    drop(conn);
    let wal = data.join("context.db-wal");
    assert!(!wal.exists());
    let before = std::fs::read(&old).unwrap();
    start_through_store_open(root.path());
    assert_eq!(std::fs::read(&old).unwrap(), before);
    assert!(!wal.exists());
    assert!(data.join("mc.db").exists());
}

/// A damaged plugin database once ended every start, and with it the whole
/// installation of CortexKit.
#[test]
fn startup_goes_on_without_a_plugin_store_it_cannot_read() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data/cortexkit/magic-context");
    std::fs::create_dir_all(&data).unwrap();
    let old = data.join("context.db");
    std::fs::write(&old, b"not sqlite").unwrap();
    start_through_store_open(root.path());
    assert!(data.join("mc.db").exists());
    assert_eq!(std::fs::read(&old).unwrap(), b"not sqlite");
    assert!(!data.join("context.db-wal").exists());
}

#[test]
fn startup_with_mc_db_does_not_open_the_legacy_file() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data/cortexkit/magic-context");
    std::fs::create_dir_all(&data).unwrap();
    drop(mc_module::context_db::ContextDb::create_for_tests(&data.join("mc.db")).unwrap());
    let old = data.join("context.db");
    std::fs::write(&old, b"not sqlite").unwrap();
    start_through_store_open(root.path());
    assert_eq!(std::fs::read(&old).unwrap(), b"not sqlite");
    assert!(!data.join("context.db-wal").exists());
}

#[test]
fn startup_opens_restored_module_stores_under_either_generations_name() {
    use mc_module::context_db::ContextDb;

    for generation_name in ["context.db", "mc.db"] {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data/cortexkit/magic-context");
        std::fs::create_dir_all(&data).unwrap();
        let original = data.join(generation_name);
        let restored = ContextDb::create_for_tests(&original).unwrap();
        restored.with_connection(|conn| {
            conn.execute_batch(
                "CREATE TABLE restored(value TEXT);
                INSERT INTO restored VALUES ('backup generation');",
            )
            .unwrap();
        });
        drop(restored);

        start_through_store_open(root.path());

        let mc = ContextDb::open(&data.join("mc.db")).unwrap();
        mc.with_connection(|conn| {
            let value: String = conn
                .query_row("SELECT value FROM restored", [], |row| row.get(0))
                .unwrap();
            assert_eq!(value, "backup generation", "{generation_name}");
        });
        assert!(!data.join("context.db").exists());
        let log = startup_logs(root.path());
        assert_eq!(
            log.lines()
                .filter(|line| line.contains("adopted the previous module store as mc.db"))
                .count(),
            usize::from(generation_name == "context.db"),
            "{log}"
        );
    }
}

#[test]
fn startup_continues_to_registration_when_the_stretch_mark_rolls_back() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data/cortexkit/magic-context");
    std::fs::create_dir_all(&data).unwrap();
    let path = data.join("mc.db");
    let store = mc_module::context_db::ContextDb::create_for_tests(&path).unwrap();
    store.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO context_store_meta VALUES ('stretch_prompt_epoch', '1');
             INSERT INTO history_stretches (session_id, harness, stretch_index,
               first_sequence, last_sequence, first_message, last_message, members,
               input_tokens, input_fingerprint, created_at, p1, p4, written_at, attempts)
             VALUES ('session', 'mock', 1, 1, 2, 1, 10, 2, 42, 'input', 1,
                       'Previously written', 'Old title', 2, 3);
             CREATE TRIGGER refuse_epoch BEFORE UPDATE OF value ON context_store_meta
             WHEN NEW.key = 'stretch_prompt_epoch'
             BEGIN SELECT RAISE(ABORT, 'epoch write refused'); END;",
        )
        .unwrap();
    });
    let read = |db: &mc_module::context_db::ContextDb| {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT m.value, s.p1, s.p4, s.attempts, s.next_attempt_at, s.written_at
                 FROM context_store_meta m, history_stretches s WHERE m.key = 'stretch_prompt_epoch'",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
                          row.get::<_, i64>(3)?, row.get::<_, Option<i64>>(4)?, row.get::<_, i64>(5)?)),
            )
            .unwrap()
        })
    };
    let before = read(&store);
    drop(store);

    let start = || {
        let output = command(root.path())
            .arg("--subc")
            .arg(root.path().join("missing-connection.json"))
            .output()
            .unwrap();
        let error = stderr(&output);
        assert!(!output.status.success());
        assert!(
            error.contains("connection file") || error.contains("missing-connection.json"),
            "startup must reach daemon registration: {error}"
        );
        assert!(!error.contains("epoch write refused"), "{error}");
    };
    start();

    let log = startup_logs(root.path());
    let message = "existing history texts were not marked for rewriting";
    let lines: Vec<_> = log.lines().filter(|line| line.contains(message)).collect();
    assert_eq!(lines.len(), 1, "{log}");
    for field in [
        "ERROR",
        "module continues",
        "rewriting is off until the next start",
        "epoch write refused",
    ] {
        assert!(lines[0].contains(field), "missing {field}: {}", lines[0]);
    }
    let reopened = mc_module::context_db::ContextDb::open(&path).unwrap();
    assert_eq!(read(&reopened), before);
    reopened.with_connection(|conn| conn.execute_batch("DROP TRIGGER refuse_epoch").unwrap());
    drop(reopened);

    // A successful retry commits even without the connection that would let
    // a runner issue Setup and start a session's writer.
    start();
    let reopened = mc_module::context_db::ContextDb::open(&path).unwrap();
    let (epoch, p1, p4, attempts, deadline, written_at) = read(&reopened);
    assert_eq!(epoch, "2");
    assert_eq!((p1, p4, written_at), (before.1, before.2, before.5));
    assert_eq!(attempts, 0);
    assert!(deadline.is_some());
}

#[test]
fn startup_refuses_an_unrenamed_session_store() {
    let root = tempfile::tempdir().unwrap();
    let data = root
        .path()
        .join("data")
        .join("cortexkit")
        .join("magic-context");
    std::fs::create_dir_all(&data).unwrap();
    drop(mc_module::context_db::ContextDb::create_for_tests(&data.join("mc.db")).unwrap());
    let old = data.join("mode3.db");
    let new = data.join("sessions.db");
    drop(mc_module::store::Store::open(&old).unwrap());
    for both in [false, true] {
        if both {
            drop(mc_module::store::Store::open(&new).unwrap());
        }
        let output = command(root.path())
            .args(["--subc", "missing-connection.json"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = stderr(&output);
        assert!(error.contains(data.to_str().unwrap()), "{error}");
        assert!(
            error.contains("mode3.db") && error.contains("sessions.db"),
            "{error}"
        );
        if both {
            assert!(error.contains("both"), "{error}");
        } else {
            for text in ["stop", "rename", "-wal", "-shm", "place-ck-mc.sh"] {
                assert!(error.contains(text), "missing {text}: {error}");
            }
        }
        assert!(old.exists());
        assert_eq!(new.exists(), both);
    }
}

#[test]
fn explicit_paths_are_shared_by_startup_and_move_in() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("explicit");
    std::fs::create_dir(&data).unwrap();
    let context = data.join("override.db");
    drop(mc_module::context_db::ContextDb::create_for_tests(&context).unwrap());
    for args in [vec!["--subc", "missing-connection.json"], vec!["move-in"]] {
        let output = command(root.path())
            .env("MAGIC_CONTEXT_DB", &context)
            .env(
                "MAGIC_CONTEXT_SESSIONS_STORE",
                data.join("override-sessions.db"),
            )
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            data.join("override-sessions.db").exists(),
            "{}",
            stderr(&output)
        );
        assert!(!root
            .path()
            .join("data/cortexkit/magic-context/mc.db")
            .exists());
        assert!(!root
            .path()
            .join("data/cortexkit/magic-context/sessions.db")
            .exists());
    }
}

#[test]
fn move_in_refuses_a_session_a_move_holds_with_its_code_and_cut() {
    use std::io::Write;
    use std::process::Stdio;

    use cortexkit_role_compaction::read::{Cursor, SessionRef};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::ModelRef;

    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data/cortexkit/magic-context");
    std::fs::create_dir_all(data.join("agent-data")).unwrap();
    drop(mc_module::context_db::ContextDb::create_for_tests(&data.join("mc.db")).unwrap());
    let target = SessionRef::new("mock-runner", "opencode2", "s1");
    let request = serde_json::json!({
        "session": target,
        "preset": "head",
        "project": null,
        "model": ModelRef::new("test", "model"),
        "context_window": 100_000,
        "output_reserve": 1000,
        "rules": ProviderRules::new(SignedParts::None, EditCost::Suffix),
        "newest": Cursor::new(1, "m1", "d"),
        "now": 1,
        // The plugin kept the session under OpenCode 1's harness.
        "source_harness": "opencode",
    });
    // Held under the runner's harness, then under the plugin's.
    for (harness, entry, expected) in [
        (
            "opencode2",
            serde_json::json!({"released": {"cut": "cut-r", "holder": "mac-b"}}),
            "session_moved: cut cut-r",
        ),
        (
            "opencode",
            serde_json::json!({"moving": {"cut": "cut-m", "state": "staged"}}),
            "session_moving: cut cut-m",
        ),
    ] {
        let mut entry = entry;
        entry["runner"] = "another-runner".into();
        entry["harness"] = harness.into();
        entry["session"] = "s1".into();
        std::fs::write(
            data.join("agent-data/journal.json"),
            serde_json::to_vec(&serde_json::json!({
                "format": "mc-agent-data-journal/1",
                "sessions": [entry],
            }))
            .unwrap(),
        )
        .unwrap();
        let mut child = command(root.path())
            .arg("move-in")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&serde_json::to_vec(&request).unwrap())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success(), "{}", stderr(&output));
        assert!(stderr(&output).contains(expected), "{}", stderr(&output));
        assert!(output.stdout.is_empty());
        let store = mc_module::store::Store::open(&data.join("sessions.db")).unwrap();
        assert!(store.read_state(&target).unwrap().is_none());
    }
}
