//! The titles and descriptions of `assets/settings-schema.json` as a person
//! reads them in Settings, and the same titles on the module page.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::config::review::catalog_value;

/// The settings right below `node`, map entries and union branches included.
fn children(node: &Value) -> Vec<(String, &Value)> {
    let mut children = Vec::new();
    for members in ["properties", "patternProperties"] {
        for (key, child) in node[members].as_object().into_iter().flatten() {
            children.push((format!("/{key}"), child));
        }
    }
    for (index, branch) in node["oneOf"].as_array().into_iter().flatten().enumerate() {
        children.push((format!("|{index}"), branch));
    }
    children.extend(node.get("items").map(|items| ("/[]".to_owned(), items)));
    children
}

fn visit<'a>(path: &str, node: &'a Value, each: &mut impl FnMut(&str, &'a Value)) {
    each(path, node);
    for (key, child) in children(node) {
        visit(&format!("{path}{key}"), child, each);
    }
}

fn text<'a>(node: &'a Value, member: &str) -> &'a str {
    node[member].as_str().unwrap_or_default()
}

/// Settings lists a group's settings under each other, below the group's own
/// title. Two equal titles there can't be told apart.
#[test]
fn titles_in_a_group_differ_from_each_other_and_from_the_group() {
    visit("", catalog_value(), &mut |path, node| {
        let mut taken = BTreeSet::new();
        // A map's entries and a union's branches are shown inside their
        // setting, whose title they may repeat.
        if node["properties"].is_object() {
            taken.insert(text(node, "title"));
        }
        for (key, child) in children(node) {
            let title = text(child, "title");
            assert!(taken.insert(title), "{path}{key}: {title:?} is taken");
        }
    });
}

/// These words are names from inside Magic Context, or words that Settings
/// says in another way: a chat, a worker, a limit, a computer.
#[test]
fn titles_and_descriptions_use_words_a_person_knows() {
    let ours = regex::Regex::new(
        r"(?i)\b(thresholds?|budgets?|dreamer|mural|primers?|sessions?|conversations?|subagents?|machine|timeout|history head)\b",
    )
    .unwrap();
    visit("", catalog_value(), &mut |path, node| {
        for member in ["title", "description"] {
            let text = text(node, member);
            assert!(!ours.is_match(text), "{path}: {member}: {text}");
        }
    });
}

/// A number without its unit makes a person guess, and Settings shows the
/// title beside the field.
#[test]
fn a_number_with_a_unit_names_it_in_its_title() {
    let mut named = BTreeSet::new();
    visit("", catalog_value(), &mut |path, node| {
        if !matches!(text(node, "type"), "integer" | "number") {
            return;
        }
        // `history_budget_percentage` is a share such as 0.15, not a percent;
        // only the entries of `execute_threshold_percentage` are.
        let unit = [
            ("tokens", "(tokens)"),
            ("percentage/", "(percent)"),
            ("_days", "(days)"),
            ("_chars", "(characters)"),
            ("_ms", "(milliseconds)"),
        ]
        .into_iter()
        .find(|(key, _)| path.contains(key));
        if let Some((_, unit)) = unit {
            let title = text(node, "title");
            assert!(title.ends_with(unit), "{path}: {title:?} without {unit}");
            named.insert(unit);
        }
    });
    assert_eq!(named.len(), 5, "{named:?}");
}

/// Two pages repeat the titles: the page of the CortexKit manual and the
/// longer explanations.
#[test]
fn the_pages_name_each_setting_by_its_title() {
    for (page, at_least) in [
        ("../../docs/module/magic-context.md", 80),
        ("docs/settings.md", 12),
    ] {
        let text_of_page = std::fs::read_to_string(page).unwrap_or_else(|_| panic!("read {page}"));
        let mut checked = 0;
        let mut lines = text_of_page.lines();
        while let Some(line) = lines.next() {
            let Some(path) = line
                .trim_start_matches('#')
                .strip_prefix(" `/")
                .and_then(|rest| rest.strip_suffix('`'))
                .filter(|_| line.starts_with("##"))
            else {
                continue;
            };
            let mut node = catalog_value();
            for key in path.split('/') {
                // The pages leave out the project id between a map and the
                // settings of one of its entries.
                if let Some(entries) = node["patternProperties"].as_object() {
                    node = entries.values().next().unwrap();
                }
                node = &node["properties"][key];
            }
            let title = format!("**{}.**", text(node, "title"));
            let shown = lines.find(|line| !line.is_empty()).unwrap_or_default();
            assert!(shown.starts_with(&title), "{page}: /{path}: {shown}");
            checked += 1;
        }
        assert!(checked >= at_least, "{page}: {checked}");
    }
}
