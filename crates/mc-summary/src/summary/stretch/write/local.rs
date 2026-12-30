use crate::context_db::StoredCompartment;
use crate::count::Counter;
use crate::memory_profile::history_settings;

use super::super::input::input_piece;
use super::child::Text;

// Store the source in the existing model field, not as a prompt instruction.
pub(in crate::summary) const SOURCE: &str = "local:summary-titles";
const NOTICE: &str = "These summaries were not summarized again.";

struct Title {
    line: String,
    chars: usize,
    importance: i32,
}

pub(super) fn text(rows: &[StoredCompartment]) -> Text {
    let titles: Vec<_> = rows
        .iter()
        .filter(|row| input_piece(row).is_some())
        .map(|row| {
            let title = row.title.replace(char::is_control, " ");
            let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
            // Use the publication date stored with the summary; no transcript
            // lookup is needed when this text is rebuilt at startup.
            let day = chrono::DateTime::from_timestamp_millis(row.created_at).map_or_else(
                || "Date unknown".into(),
                |date| date.date_naive().to_string(),
            );
            let line = format!("\n- {title} · {day}");
            Title {
                chars: line.chars().count(),
                line,
                importance: row.importance,
            }
        })
        .collect();
    let mut ranked: Vec<_> = (0..titles.len()).collect();
    ranked.sort_by_key(|&index| (std::cmp::Reverse(titles[index].importance), index));
    let forms = history_settings()
        .accepted
        .map(|limit| Some(form(&titles, &ranked, limit)));
    let counter = Counter::for_model(None);
    let form_tokens = forms
        .each_ref()
        .map(|form| form.as_ref().map(|body| counter.count(body)));
    Text {
        forms,
        form_tokens,
        model: SOURCE.into(),
        child: None,
    }
}

fn omitted(count: usize) -> String {
    if count == 0 {
        String::new()
    } else {
        format!("\n{count} more titles not shown.")
    }
}

fn form(titles: &[Title], ranked: &[usize], limit: usize) -> String {
    let mut chars = NOTICE.chars().count();
    let mut shown = vec![false; titles.len()];
    let mut left = titles.len();
    if chars + titles.iter().map(|title| title.chars).sum::<usize>() <= limit {
        shown.fill(true);
        left = 0;
    } else {
        // Choose by importance, then restore chronology for the printed list.
        // Reserve room for the omission count before admitting another title.
        for &index in ranked {
            let next = chars + titles[index].chars;
            if next + omitted(left - 1).chars().count() <= limit {
                shown[index] = true;
                chars = next;
                left -= 1;
            }
        }
    }
    let mut text = NOTICE.to_owned();
    for (title, shown) in titles.iter().zip(shown) {
        if shown {
            text.push_str(&title.line);
        }
    }
    text.push_str(&omitted(left));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_form_keeps_the_most_important_titles_it_can_print_in_order() {
        let rows: Vec<_> = (1..=4)
            .map(|i| StoredCompartment {
                sequence: i,
                start_message: i,
                end_message: i,
                start_message_id: format!("m{i}"),
                end_message_id: format!("m{i}"),
                title: format!("Earlier item {i}"),
                content: "Some earlier work.".into(),
                importance: if i == 2 || i == 4 { 100 } else { 1 },
                created_at: i * 86_400_000,
                ..StoredCompartment::default()
            })
            .collect();
        let made = text(&rows);
        for (form, limit) in made.forms.iter().zip(history_settings().accepted) {
            let form = form.as_deref().unwrap();
            assert!(form.chars().count() <= limit);
            assert_eq!(form.lines().next(), Some(NOTICE));
        }
        let full = made.forms[0].as_deref().unwrap();
        let short = made.forms[3].as_deref().unwrap();
        assert_eq!(
            full.lines().skip(1).collect::<Vec<_>>(),
            [
                "- Earlier item 1 · 1970-01-02",
                "- Earlier item 2 · 1970-01-03",
                "- Earlier item 3 · 1970-01-04",
                "- Earlier item 4 · 1970-01-05",
            ]
        );
        assert_eq!(
            short.lines().skip(1).collect::<Vec<_>>(),
            [
                "- Earlier item 2 · 1970-01-03",
                "- Earlier item 4 · 1970-01-05",
                "2 more titles not shown.",
            ]
        );
    }
}
