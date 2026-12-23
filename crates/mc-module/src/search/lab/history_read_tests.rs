use serde_json::json;

use super::generated_history as generated;
use super::*;

/// One chat with the person's message 4 and 9, and these summaries: their
/// first and last message, and their text.
fn chat(summaries: &[(i64, i64, String)]) -> (Connection, HistoryScope) {
    let conn = crate::context_db::ContextDb::fresh_in_memory();
    generated::chat(&conn, "p", "s", 9);
    for number in [4, 9] {
        generated::message(&conn, "s", number, "user", "Please decide.");
    }
    for (sequence, (start, end, text)) in summaries.iter().enumerate() {
        conn.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
             VALUES ('s','mock',?1,?2,?3,'Title '||?1,?4,1)",
            params![sequence as i64, start, end, text],
        )
        .unwrap();
    }
    let scope = HistoryScope::load(&conn, "p", None, true).unwrap();
    (conn, scope)
}

fn read(conn: &Connection, scope: &HistoryScope, input: Value) -> ReadHistory {
    history_read(conn, "p", scope, &input).unwrap()
}

#[test]
fn a_message_two_summaries_share_opens_both_oldest_first() {
    let (conn, scope) = chat(&[
        (4, 8, "The later work.".into()),
        (1, 4, "The earlier work.".into()),
    ]);
    let answer = read(&conn, &scope, json!({"ref":"4"}));
    let (earlier, later) = answer.text.split_once("ref=4-8 ").unwrap();
    assert!(
        earlier.contains("The summaries of the work it belongs to follow.")
            && earlier.contains("ref=1-4 ")
            && earlier.contains("The earlier work."),
        "{}",
        answer.text
    );
    assert!(later.ends_with("title=Title 0\nThe later work."), "{later}");
    assert_eq!(answer.opened, ["1-4", "4-8"]);
    assert_eq!(answer.opened_person.as_deref(), Some("4"));
    assert_eq!(scope.verdict_citation(&conn, "p", "4").unwrap(), "4");
}

#[test]
fn summaries_that_end_at_the_same_message_open_as_far_as_they_fit() {
    let texts = ["a", "b", "c"].map(|letter| format!("{letter}. ").repeat(100));
    let short = [3, 5, 7]
        .into_iter()
        .zip(&texts)
        .map(|(start, text)| (start, 9, text.clone()))
        .collect::<Vec<_>>();
    let (conn, scope) = chat(&short);
    let answer = read(&conn, &scope, json!({"ref":"9"}));
    assert_eq!(answer.opened, ["3-9", "5-9", "7-9"]);
    for text in &texts {
        assert!(answer.text.contains(text.trim_end()), "{}", answer.text);
    }
    assert!(!answer.text.contains("history_read"), "{}", answer.text);

    let long = short
        .iter()
        .map(|(start, end, text)| (*start, *end, text.repeat(30)))
        .collect::<Vec<_>>();
    let (conn, scope) = chat(&long);
    let answer = read(&conn, &scope, json!({"ref":"9"}));
    assert_eq!(answer.opened, ["3-9"]);
    assert!(
        answer.text.ends_with(
            "\n\n2 more of these summaries: history_read {\"ref\":\"5-9\"}, {\"ref\":\"7-9\"}"
        ),
        "{}",
        answer.text
    );
    assert!(answer.text.chars().count() <= 16_000);
    // Each of them opens by its own reference.
    assert_eq!(read(&conn, &scope, json!({"ref":"7-9"})).opened, ["7-9"]);
}

#[test]
fn a_reference_two_summaries_have_opens_both_and_can_be_cited() {
    let (conn, scope) = chat(&[
        (5, 9, "The first account.".into()),
        (5, 9, "The second account.".into()),
    ]);
    let answer = read(&conn, &scope, json!({"ref":"5-9"}));
    let (first, second) = answer.text.split_once("\n\n").unwrap();
    assert!(first.contains("ref=5-9 ") && first.ends_with("The first account."));
    assert!(second.contains("ref=5-9 ") && second.ends_with("The second account."));
    for reference in ["5-9", "history:5-9"] {
        assert_eq!(
            scope.verdict_citation(&conn, "p", reference).unwrap(),
            "5-9"
        );
    }

    // When they don't fit together, following the calls reads all of both.
    let texts = ["first", "second"].map(|word| {
        (0..3_000)
            .map(|n| format!("{word}{n}. "))
            .collect::<String>()
    });
    let (conn, scope) = chat(&[(5, 9, texts[0].clone()), (5, 9, texts[1].clone())]);
    let mut input = json!({"ref":"5-9"});
    let mut all = String::new();
    for _ in 0..20 {
        let answer = read(&conn, &scope, input).text;
        assert!(answer.chars().count() <= 16_000);
        all.push_str(&answer);
        let Some((_, call)) = answer.split_once("history_read ") else {
            break;
        };
        input = serde_json::Deserializer::from_str(call)
            .into_iter()
            .next()
            .unwrap()
            .unwrap();
    }
    for word in ["first", "second"] {
        for n in 0..3_000 {
            assert!(all.contains(&format!("{word}{n}.")), "{word}{n} is missing");
        }
    }
    assert!(history_read(&conn, "p", &scope, &json!({"ref":"5-9","offset":90_000})).is_err());
}
