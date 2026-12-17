use cortexkit_role_compaction::part::{Part, Seal, ToolPart, ToolStatus};
use cortexkit_role_compaction::read::{Detail, Head, ReadPage, ReadRequest, Select};
use serde_json::json;

use super::*;

struct Transcript(Vec<Entry>);

impl EntryReader for Transcript {
    async fn read_entries(
        &self,
        _: &SessionRef,
        request: ReadRequest,
    ) -> Result<ReadPage, crate::client::ClientError> {
        assert_eq!(request.detail, Detail::Full);
        let Select::After { after_ordinal, .. } = request.select else {
            panic!("expected an ordinal read");
        };
        let entries = self
            .0
            .iter()
            .filter(|entry| entry.ordinal > after_ordinal.unwrap_or(0))
            .cloned()
            .collect();
        Ok(ReadPage::new(entries, Head::new()))
    }
}

impl Transcript {
    async fn expand(&self, input: Value) -> String {
        super::run(
            self,
            &SessionRef::new("test", "mock", "expand"),
            reads::Limits::default(),
            &input,
            None,
            crate::count::Counter::for_model(None),
            NumbersUnknown {
                refused: &mut Default::default(),
                summarized: false,
            },
        )
        .await
        .unwrap()
    }
}

fn row(ordinal: u64, role: Role, parts: Vec<Part>) -> Entry {
    Entry::new(ordinal, format!("m{ordinal}"), role, 0, parts)
}

fn text(words: &str) -> Part {
    Part::new("text", PartBody::Text { text: words.into() })
}

fn reasoning(seal: Seal, text: Option<&str>) -> Part {
    Part::new(
        "0",
        PartBody::Reasoning {
            text: text.map(Into::into),
            text_bytes: text.map(|text| text.len() as u64),
        },
    )
    .with_seal(seal)
}

fn tool(id: &str, name: &str, input: Value, output: &str) -> Part {
    let tool = ToolPart::new(id, name, input, ToolStatus::Completed).with_output(output);
    Part::new(id, PartBody::Tool(tool))
}

fn model_runner() -> Transcript {
    // The Model Runner's compaction entries keep an ordinal for empty
    // assistant steps and join native tool results onto the assistant's calls.
    let read = tool("read", "read", json!({"path":"README.md"}), "A sample file");
    let reduce = tool("reduce", "ctx_reduce", json!({"drop":"3"}), "Queued");
    Transcript(vec![
        row(1, Role::Assistant, vec![]),
        row(2, Role::Assistant, vec![text("sent")]),
        row(3, Role::Assistant, vec![reasoning(Seal::Encrypted, None)]),
        row(
            4,
            Role::Assistant,
            vec![reasoning(Seal::Encrypted, None), read, reduce.clone()],
        ),
        row(5, Role::Assistant, vec![reduce]),
        row(6, Role::Assistant, vec![text("I sent the patch.")]),
        row(7, Role::Assistant, vec![]),
    ])
}

fn third_party_harness() -> Transcript {
    // The OpenCode 2 tool part carries its completed output on the call.
    // The compaction read may also contain reasoning with a stored summary.
    Transcript(vec![
        row(1, Role::Assistant, vec![text(" \n")]),
        row(2, Role::Assistant, vec![reasoning(Seal::Signed, Some("private"))]),
        row(
            3,
            Role::Assistant,
            vec![tool("read", "read", json!({"path":"README.md"}), "A sample file")],
        ),
        row(
            4,
            Role::User,
            vec![text(concat!(
                "<system-reminder>\nInbox: 3 notices (1 wake).\n\n",
                "## Room posts\n##work (rm_work)\n  [#7 reply to #5] Ada: Raw room payload.\n\n",
                "## Worker completions\nWork wi_notes \"Read notes\" finished (completed).\n\n",
                "## worker_notice\nYour worker on \"Read notes\" (wi_notes) sent a normal notice.\n",
                "The notes are ready.\n",
                "</system-reminder>"
            ))],
        ),
        row(
            5,
            Role::User,
            vec![text("<system-reminder>\nBackground bash job finished.\n</system-reminder>")],
        ),
    ])
}

mod red_controls {
    use super::*;

    #[tokio::test]
    async fn verbose_lists_only_entries_with_something_to_pick() {
        let answer = model_runner()
            .expand(json!({"start":1,"end":7,"verbose":true}))
            .await;
        let ordinals: Vec<_> = answer
            .lines()
            .filter(|line| line.starts_with('['))
            .collect();
        assert_eq!(
            ordinals,
            ["[4] A (assistant)", "[6] A (assistant)"],
            "{answer}"
        );

        // Some runner reads can return the result on a separate user row.
        // It should not be listed twice when the corresponding call has it.
        let mut transcript = third_party_harness();
        transcript
            .0
            .push(row(6, Role::User, transcript.0[2].parts.clone()));
        let answer = transcript
            .expand(json!({"start":1,"end":6,"verbose":true}))
            .await;
        assert!(
            !answer.contains("[1]") && !answer.contains("[2]"),
            "{answer}"
        );
        assert!(answer.contains("[3] A (assistant)"), "{answer}");
        assert!(!answer.contains("[6]"), "{answer}");
        assert_eq!(answer.matches("tool read").count(), 1, "{answer}");
    }

    #[tokio::test]
    async fn verbose_notice_uses_the_same_lines_as_the_normal_transcript() {
        let transcript = third_party_harness();
        let normal = transcript.expand(json!({"start":4,"end":5})).await;
        let verbose = transcript
            .expand(json!({"start":4,"end":5,"verbose":true}))
            .await;
        for line in [
            "Room #work: 1 post (Ada)",
            "Worker \"Read notes\": finished (completed)",
            "Worker \"Read notes\": The notes are ready.",
        ] {
            assert!(normal.contains(&format!("[4] {line}")), "{normal}");
            assert!(verbose.contains(&format!("    • {line}")), "{verbose}");
        }
        assert!(verbose.contains("[4] U (user)"), "{verbose}");
        for hidden in [
            "[5]",
            "<system-reminder>",
            "Raw room payload",
            "Background bash",
        ] {
            assert!(!verbose.contains(hidden), "{verbose}");
        }
    }
}

#[tokio::test]
async fn range_hides_housekeeping_but_keeps_useful_parts_and_exact_recovery() {
    let transcript = model_runner();
    let normal = transcript.expand(json!({"start":1,"end":7})).await;
    let verbose = transcript
        .expand(json!({"start":1,"end":7,"verbose":true}))
        .await;
    for hidden in ["[reasoning]", "ctx_reduce", "Queued", "• sent"] {
        assert!(!normal.contains(hidden), "{normal}");
        assert!(!verbose.contains(hidden), "{verbose}");
    }
    assert!(normal.contains("TC: read(README.md)"), "{normal}");
    assert!(
        verbose.contains("tool read(README.md) → output ~"),
        "{verbose}"
    );
    assert!(verbose.contains("• I sent the patch."), "{verbose}");
    let reduce = transcript.expand(json!({"message":5})).await;
    assert!(
        reduce.contains("[5] A (assistant) — full recovery:"),
        "{reduce}"
    );
    assert!(
        reduce.contains("[tool: ctx_reduce #reduce]") && reduce.contains("Queued"),
        "{reduce}"
    );
}

/// A description, which some hosts add to every shell call, never hides the
/// call's key argument, in either range form: both show, joined by ` — `.
/// With no key argument, or one equal to the description, the description
/// stands alone; with no description the call shows as `name(key arg)`.
#[tokio::test]
async fn both_range_forms_keep_the_key_argument_beside_a_description() {
    let calls = [
        (
            "shell",
            json!({"command": "cat PLAYBOOK.md\n  | head", "description": "Read the playbook"}),
            "TC: Read the playbook — cat PLAYBOOK.md | head",
            "tool shell(Read the playbook — cat PLAYBOOK.md | head)",
        ),
        (
            "shell",
            json!({"command": "make", "description": "make"}),
            "TC: make",
            "tool shell(make)",
        ),
        (
            "shell",
            json!({"command": "git status\n --short"}),
            "TC: shell(git status --short)",
            "tool shell(git status --short)",
        ),
        (
            "read",
            json!({"filePath": "src/index.ts", "description": "Read the entry"}),
            "TC: Read the entry — src/index.ts",
            "tool read(Read the entry — src/index.ts)",
        ),
        (
            "task",
            json!({"prompt": "Look around", "description": "Explore"}),
            "TC: Explore",
            "tool task(Explore)",
        ),
        (
            "read",
            json!({"filePath": "src/lib.rs"}),
            "TC: read(src/lib.rs)",
            "tool read(src/lib.rs)",
        ),
    ];
    let parts = calls
        .iter()
        .enumerate()
        .map(|(i, (name, input, _, _))| tool(&format!("call{i}"), name, input.clone(), "ok"))
        .collect();
    let transcript = Transcript(vec![
        row(1, Role::User, vec![text("Look at the project.")]),
        row(2, Role::Assistant, parts),
    ]);
    let normal = transcript.expand(json!({"start":1,"end":2})).await;
    let verbose = transcript
        .expand(json!({"start":1,"end":2,"verbose":true}))
        .await;
    let line: Vec<_> = calls.iter().map(|(_, _, line, _)| *line).collect();
    assert!(
        normal.contains(&format!("[2] A: {}", line.join(" / "))),
        "{normal}"
    );
    for (_, _, _, preview) in &calls {
        assert!(
            verbose.contains(&format!("    • {preview} → output ~")),
            "{verbose}"
        );
    }
}

#[tokio::test]
async fn normal_range_with_unsent_content_still_hides_reduce_calls() {
    let mut transcript = model_runner();
    transcript.0[5].parts[0].omitted = true;
    let answer = transcript.expand(json!({"start":4,"end":6})).await;
    assert!(
        answer.contains("(not sent to the model)\n  [text]\nI sent the patch."),
        "{answer}"
    );
    for hidden in ["ctx_reduce", "Queued", "[5]"] {
        assert!(!answer.contains(hidden), "{answer}");
    }
}

#[tokio::test]
async fn verbose_explains_an_all_hidden_range_and_recovers_its_ordinals() {
    let transcript = model_runner();
    let answer = transcript
        .expand(json!({"start":1,"end":3,"verbose":true}))
        .await;
    assert!(answer.contains("Messages 1-3 (verbose)"), "{answer}");
    assert!(answer.contains("No entries to list."), "{answer}");
    assert!(answer.contains("left out"), "{answer}");
    assert!(answer.contains("ctx_expand(message=<ordinal>)"), "{answer}");
    let empty = transcript.expand(json!({"message":1})).await;
    assert!(
        empty.contains("[1] A (assistant) — full recovery:"),
        "{empty}"
    );
    assert!(empty.contains("no recoverable content"), "{empty}");
    let sent = transcript.expand(json!({"message":2})).await;
    assert!(
        sent.contains("[2] A (assistant) — full recovery:") && sent.ends_with("\nsent"),
        "{sent}"
    );
}
