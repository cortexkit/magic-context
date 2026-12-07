use super::*;

#[tokio::test(start_paused = true)]
async fn changing_a_memory_field_or_a_notes_chat_while_waiting_keeps_both_rows() {
    // Each change leaves the other checked fields alone so that none can
    // accidentally cover for a missing comparison at the write.
    for (level, table, change) in [
        ("project", "memories", "status = 'archived'"),
        ("project", "memories", "category = 'swe:conventions'"),
        ("project", "memories", "normalized_hash = 'other'"),
        ("project", "memories", "content = 'Changed independently'"),
        ("note", "notes", "session_id = 's-other'"),
    ] {
        let owner = Owner::new();
        let conn = owner.conn();
        let command = DeleteCommand::seed(&conn, level);
        let request = command.params(&owner, "changing", &command.ids).await;
        let (check, entered, release) = hold_check();
        let mut run = Box::pin(owner.call_with_check("commands.run", request, &check));
        ready_to_release(run.as_mut(), entered).await;
        assert_eq!(
            conn.execute(
                &format!("UPDATE {table} SET {change} WHERE id = ?1"),
                [command.ids[1]],
            )
            .unwrap(),
            1
        );
        let before = snapshot(&conn);
        release.send(Ok(())).unwrap();
        assert_eq!(run.await.unwrap()["outcome"], "preview_stale", "{change}");
        assert_eq!(snapshot(&conn), before, "{change}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_chat_held_during_the_prompt_keeps_its_notes() {
    let owner = Owner::new();
    let conn = owner.conn();
    let command = DeleteCommand::seed(&conn, "note");
    let request = command.params(&owner, "held-chat", &command.ids).await;
    let (check, entered, release) = hold_check();
    let mut run = Box::pin(owner.call_with_check("commands.run", request, &check));
    ready_to_release(run.as_mut(), entered).await;
    let gate = owner.module.journal().gate();
    assert!(gate.try_hold_deciding("s1"));
    assert!(gate.check_any_runner("mock", "s1").is_err());
    let before = snapshot(&conn);
    release.send(Ok(())).unwrap();
    assert_eq!(run.await.unwrap()["outcome"], "preview_stale");
    assert_eq!(snapshot(&conn), before);
}

#[tokio::test(start_paused = true)]
async fn a_missing_or_replaced_prompt_record_voids_the_yes() {
    for (state, rewrite) in [
        ("removed", "DELETE FROM owner_command_answers"),
        (
            "replaced",
            r#"UPDATE owner_command_answers SET answer = '{"outcome":"approval_declined"}'"#,
        ),
    ] {
        let owner = Owner::new();
        let conn = owner.conn();
        let command = DeleteCommand::seed(&conn, "project");
        let request = command.params(&owner, "marker", &command.ids).await;
        let (check, entered, release) = hold_check();
        let mut run = Box::pin(owner.call_with_check("commands.run", request, &check));
        ready_to_release(run.as_mut(), entered).await;
        let sessions = Connection::open(owner.dir.path().join("sessions.db")).unwrap();
        assert_eq!(sessions.execute(rewrite, []).unwrap(), 1);
        let stored = answers(&sessions);
        let before = snapshot(&conn);
        release.send(Ok(())).unwrap();
        assert_eq!(
            run.await.expect_err(state).code,
            "unavailable",
            "{state} marker must veto deletion"
        );
        assert_eq!(snapshot(&conn), before);
        assert_eq!(answers(&sessions), stored);
    }
}

fn answers(sessions: &Connection) -> BTreeMap<String, String> {
    sessions
        .prepare("SELECT request_id, answer FROM owner_command_answers")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn invalid_and_stale_delete_runs_keep_their_own_refusals_while_a_prompt_waits() {
    let owner = Owner::new();
    let conn = owner.conn();
    let command = DeleteCommand::seed(&conn, "project");
    let leader = command.params(&owner, "leader", &command.ids[..1]).await;
    let other = command.params(&owner, "other", &command.ids[1..]).await;
    let mut stale = other.clone();
    stale["preview_version"] = json!("stale");
    let mut unknown = other.clone();
    unknown["args"]["ids"] = json!("98765432");
    let mut malformed = other.clone();
    malformed.as_object_mut().unwrap().remove("preview_version");
    let cases = [
        ("stale", stale, Ok(json!({"outcome":"preview_stale"}))),
        ("unknown", unknown, Err(wire::INVALID_PARAMS)),
        ("malformed", malformed, Err(wire::INVALID_PARAMS)),
    ];
    let (check, entered, release) = hold_check();
    let mut run = Box::pin(owner.call_with_check("commands.run", leader, &check));
    let mut entered = Some(entered);
    let sessions = Connection::open(owner.dir.path().join("sessions.db")).unwrap();
    let before = snapshot(&conn);
    let mut idle = Vec::new();
    for phase in ["idle", "waiting"] {
        if phase == "waiting" {
            ready_to_release(run.as_mut(), entered.take().unwrap()).await;
        }
        for (index, (case, input, expected)) in cases.iter().enumerate() {
            let request_id = format!("{case}-{phase}");
            let mut input = input.clone();
            input["request_id"] = json!(request_id);
            let result = owner
                .call_with_check("commands.run", input, &no_prompt)
                .await;
            assert_eq!(
                result
                    .as_ref()
                    .cloned()
                    .map_err(|error| error.code.as_str()),
                *expected,
                "{case} while {phase}"
            );
            let reply = match result {
                Ok(reply) => {
                    assert_eq!(answers(&sessions)[&request_id], reply.to_string());
                    reply
                }
                Err(error) => {
                    assert!(!answers(&sessions).contains_key(&request_id));
                    serde_json::to_value(error).unwrap()
                }
            };
            if phase == "idle" {
                idle.push(reply);
            } else {
                assert_eq!(reply, idle[index]);
            }
        }
    }
    assert_eq!(
        owner
            .call_with_check("commands.run", other.clone(), &no_prompt)
            .await
            .unwrap()["outcome"],
        "approval_busy"
    );
    release.send(Err(CheckError::Declined)).unwrap();
    assert_eq!(run.await.unwrap()["outcome"], "approval_declined");
    assert_eq!(
        owner
            .call_with_check("commands.run", other, &no_prompt)
            .await
            .unwrap()["outcome"],
        "approval_busy"
    );
    assert_eq!(snapshot(&conn), before);
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_delete_expires_and_replays_its_refusal() {
    let owner = Owner::new();
    let conn = owner.conn();
    let command = DeleteCommand::seed(&conn, "project");
    let request = command.params(&owner, "unanswered", &command.ids).await;
    let before = snapshot(&conn);
    let reply = owner
        .call_with_check(
            "commands.run",
            request.clone(),
            &check_that_answers_too_late,
        )
        .await
        .unwrap();
    assert_eq!(reply, json!({"outcome":"approval_expired"}));
    assert_eq!(
        owner
            .call_with_check("commands.run", request, &no_prompt)
            .await
            .unwrap(),
        reply
    );
    assert_eq!(snapshot(&conn), before);
}

#[tokio::test(start_paused = true)]
async fn a_finished_delete_logs_only_its_command_count_outcome_and_wait_once() {
    let owner = Owner::new();
    let conn = owner.conn();
    let command = DeleteCommand::seed(&conn, "note");
    let request = command.params(&owner, "log-record", &command.ids).await;
    let ((), logs) = crate::test_log::logged_async(async {
        let reply = owner
            .call_with_check("commands.run", request.clone(), &|_, _| {
                Box::pin(async {
                    use tokio::time::{advance, Duration};
                    advance(Duration::from_millis(456)).await;
                    Ok(())
                })
            })
            .await
            .unwrap();
        assert_eq!(reply["outcome"], "applied");
        assert_eq!(
            owner
                .call_with_check("commands.run", request, &no_prompt)
                .await
                .unwrap(),
            reply
        );
    })
    .await;
    let lines: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("ck-mc: permanent delete finished"))
        .collect();
    assert_eq!(lines.len(), 1, "{logs}");
    for field in [
        "command_id=\"note_delete\"",
        "row_kind=\"note\"",
        "row_count=2",
        "outcome=\"applied\"",
        "prompt_ms=456",
    ] {
        assert!(lines[0].contains(field), "missing {field}: {logs}");
    }
    for private in [
        INJECTION,
        "A second selected row.",
        "log-record",
        "row_ids",
        "targets",
    ] {
        assert!(
            !lines[0].contains(private),
            "unexpected field {private}: {logs}"
        );
    }
}
