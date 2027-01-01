//! The titles and descriptions of `assets/settings-schema.json` as a person
//! reads them in Settings, and the same titles on the module page.

use std::collections::BTreeSet;

use serde_json::Value;
use subc_client_rs::config::{Layer, LayerValue, ValidationContext};

use crate::config::review::catalog_value;
use crate::dreamer::engine::task_words;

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
    for kind in task_kinds() {
        let (title, description) = task_words(kind).unwrap();
        for text in [title, description] {
            assert!(!ours.is_match(text), "{kind}: {text}");
        }
    }
}

/// Settings leaves out a setting marked as hidden. A group with nothing else
/// in it would be an empty heading, so it must be marked as well. The keys
/// stay valid for the files that have them.
#[test]
fn a_group_with_only_hidden_settings_is_hidden_too() {
    let hidden = |node: &Value| node["x-ck-hidden"] == true;
    let mut found = Vec::new();
    visit("", catalog_value(), &mut |path, node| {
        let Some(settings) = node["properties"].as_object() else {
            return;
        };
        if settings.values().all(hidden) {
            assert!(hidden(node), "{path} would be an empty heading");
            found.push(path.to_owned());
        }
    });
    assert_eq!(found, ["/dreamer/tasks/lift-workspace"]);

    let file = serde_json::json!({
        "dreamer": {"tasks": {"lift-workspace": {"schedule": "0 4 * * *"}}}
    });
    crate::config::review::schema()
        .review_tuple(
            &[LayerValue::new(Layer::User, file)],
            &ValidationContext::new(crate::MODULE_ID, None),
        )
        .expect("a file with the hidden key is valid");
}

#[test]
fn own_chats_is_visible_and_valid_only_in_the_persons_settings() {
    let group = &catalog_value()["properties"]["own_chats"];
    let manage = &group["properties"]["manage"];
    assert!(group.get("x-ck-hidden").is_none());
    assert!(manage.get("x-ck-hidden").is_none());
    assert_eq!(group["x-ck-layers"], serde_json::json!(["user"]));
    assert_eq!(manage["x-ck-layers"], serde_json::json!(["user"]));
    assert_eq!(manage["default"], "all");
    assert_eq!(manage["x-ck-level"], "simple");
    assert_eq!(manage["x-ck-apply"], "live");

    let schema = crate::config::review::schema();
    let context = ValidationContext::new(crate::MODULE_ID, None);
    for mode in ["all", "memories", "nothing"] {
        let file = serde_json::json!({"own_chats": {"manage": mode}});
        assert!(schema.validate_layer(Layer::User, &file, &context).is_ok());
        for layer in [Layer::Workspace, Layer::Project] {
            assert!(schema.validate_layer(layer, &file, &context).is_err());
        }
    }
    assert!(schema
        .validate_layer(
            Layer::User,
            &serde_json::json!({"own_chats": {"manage": "sometimes"}}),
            &context,
        )
        .is_err());
}

/// Every kind the module schedules or runs.
fn task_kinds() -> BTreeSet<&'static str> {
    crate::dreamer::engine::scheduled_kinds()
        .chain(crate::dreamer::tasks().iter().map(|task| task.kind()))
        .collect()
}

/// A person reads a nightly task's name in Settings, in the Dreamer tab, in
/// the command that runs it and in AI Model Routing. It is one task, so it
/// has one name.
#[test]
fn a_nightly_task_has_the_same_words_in_settings_and_in_the_dreamer_tab() {
    let settings = catalog_value()
        .pointer("/properties/dreamer/properties/tasks/properties")
        .and_then(Value::as_object)
        .unwrap();
    let mut without_settings = Vec::new();
    for kind in task_kinds() {
        let words = task_words(kind).unwrap();
        match settings.get(kind) {
            Some(task) => {
                assert_eq!(
                    words,
                    (text(task, "title"), text(task, "description")),
                    "{kind}"
                );
            }
            None => without_settings.push(kind),
        }
    }
    // The module doesn't run this kind itself: `refresh-primers` collects the
    // questions first. The kind still has a default schedule, so it has words.
    assert_eq!(without_settings, ["promote-primers"]);
    assert!(settings.keys().all(|kind| task_words(kind).is_some()));
}

/// The apps' command list names the tasks too, and its contract limits how
/// long a label may be. One label that is too long makes the whole list
/// invalid, and then no command of this module is offered. The installed packs
/// decide which tasks the list has, so every kind is checked here.
#[test]
fn every_task_name_is_a_valid_label_of_the_commands() {
    use crate::user_commands::dreamer::{task_fact, task_title};
    use cortexkit_role_user_commands::{Arg, ArgKind, ChoiceOption};

    for kind in task_kinds() {
        let mut task = Arg::new("task", ArgKind::Choice, "Task");
        task.options = Some(vec![ChoiceOption::new(kind, task_title(kind))]);
        task.check()
            .unwrap_or_else(|error| panic!("{kind}: {error:?}"));
        for continues in [false, true] {
            task_fact(kind, continues)
                .check()
                .unwrap_or_else(|error| panic!("{kind}, continues: {continues}: {error:?}"));
        }
    }
    assert!(!crate::user_commands::describe().commands.is_empty());
}

/// The manual's table of nightly tasks repeats the same words.
#[test]
fn the_manuals_table_of_nightly_tasks_has_their_words() {
    let page = std::fs::read_to_string("../../docs/module/magic-context.md").unwrap();
    let words: BTreeSet<_> = task_kinds()
        .into_iter()
        .map(|kind| task_words(kind).unwrap())
        .collect();
    let rows: Vec<_> = page
        .lines()
        .skip_while(|line| *line != "| Task | Runs by default | What it does |")
        .skip(2)
        .take_while(|line| line.starts_with('|'))
        .collect();
    assert!(rows.len() >= 9, "{rows:?}");
    for row in rows {
        let row = row.replace('`', "");
        let cells: Vec<_> = row.trim_matches('|').split('|').map(str::trim).collect();
        assert!(words.contains(&(cells[0], cells[2])), "{row}");
    }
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
