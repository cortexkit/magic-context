//! How the history head writes memories: the memory blocks of `m[0]`, the
//! user profile's bullets, and the memory-update lines of `m[1]`. Which
//! memories it shows is chosen in [`crate::head_memories`].

use std::cmp::Ordering;

use crate::context_db::StoredMemory;
use crate::memory_categories::Categories;

fn escape_attr(text: &str) -> String {
    escape_content(text).replace('"', "&quot;")
}

pub(crate) fn escape_content(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
/// The session profile's order of category groups
/// ([`Categories::group_order`]), then id.
fn tag_order(categories: &Categories, left: (&str, i64), right: (&str, i64)) -> Ordering {
    categories
        .group_order(left.0, right.0)
        .then(left.1.cmp(&right.1))
}

/// `#id: fact`. Importance decides selection but is left off the line, so
/// re-scoring a memory never changes the bytes.
pub fn render_line(memory: &StoredMemory) -> String {
    let mut end = memory.content.len().min(64 * 1024);
    while !memory.content.is_char_boundary(end) {
        end -= 1;
    }
    let content = escape_content(&memory.content[..end]).replace('\n', "\n  ");
    format!("#{}: {content}", memory.id)
}

/// The memories grouped by category inside `<wrapper>`, in the order of the
/// session's `categories`, or nothing.
pub fn render_block(memories: &[StoredMemory], wrapper: &str, categories: &Categories) -> String {
    render_lines(
        memories
            .iter()
            .map(|memory| (memory.category.clone(), memory.id, render_line(memory)))
            .collect(),
        wrapper,
        categories,
        None,
    )
}

/// Rendered lines, each with its category tag and memory id, grouped by tag
/// inside `<wrapper>` in the order of `categories`, or nothing. `guide`, a
/// line about the categories themselves, comes first, also alone.
pub(crate) fn render_lines(
    mut lines: Vec<(String, i64, String)>,
    wrapper: &str,
    categories: &Categories,
    guide: Option<String>,
) -> String {
    if lines.is_empty() && guide.is_none() {
        return String::new();
    }
    lines.sort_by(|left, right| tag_order(categories, (&left.0, left.1), (&right.0, right.1)));
    let mut out = vec![format!("<{wrapper}>")];
    out.extend(guide);
    let mut open: Option<&str> = None;
    for (tag, _, line) in &lines {
        if open != Some(tag.as_str()) {
            if let Some(category) = open {
                out.push(format!("</{}>", escape_attr(category)));
            }
            open = Some(tag);
            out.push(format!("<{}>", escape_attr(tag)));
        }
        out.push(line.clone());
    }
    if let Some(category) = open {
        out.push(format!("</{}>", escape_attr(category)));
    }
    out.push(format!("</{wrapper}>"));
    out.join("\n")
}

/// A user-profile line, `#id: Prefers X`: `User prefers X` reads as
/// `Prefers X` under the profile heading. The id lets a memory-update line
/// in `m[1]` say which profile line changed.
pub(crate) fn profile_line(id: i64, content: &str) -> String {
    let content = match content.strip_prefix("User ") {
        Some(rest) => {
            let mut chars = rest.chars();
            chars.next().map_or(String::new(), |first| {
                first.to_uppercase().chain(chars).collect()
            })
        }
        None => content.to_owned(),
    };
    format!("#{id}: {}", escape_content(&content))
}

/// The profile's lines (id and text, in order) inside `<wrapper>`, or
/// nothing.
pub fn render_profile(profile: &[(i64, &str)], wrapper: &str) -> String {
    profile_block(
        profile.iter().map(|(id, text)| profile_line(*id, text)),
        wrapper,
    )
}

pub(crate) fn profile_block(lines: impl IntoIterator<Item = String>, wrapper: &str) -> String {
    let mut lines = lines.into_iter().peekable();
    if lines.peek().is_none() {
        return String::new();
    }
    let mut out = vec![format!("<{wrapper}>")];
    out.extend(lines);
    out.push(format!("</{wrapper}>"));
    out.join("\n")
}

fn category_attribute(category: Option<&str>) -> String {
    category
        .filter(|category| !category.is_empty())
        .map(|category| format!(" category=\"{}\"", escape_attr(category)))
        .unwrap_or_default()
}

/// The `m[1]` line for a memory whose text was replaced. `level` says which
/// block of the head the memory belongs to (`global` for the user profile).
pub fn updated_line(id: i64, level: &str, category: Option<&str>, text: &str) -> String {
    format!(
        "  <updated id=\"{id}\" level=\"{}\"{}>{}</updated>",
        escape_attr(level),
        category_attribute(category),
        escape_content(text)
    )
}

/// The `m[1]` line for a new memory, saved or produced by a merge.
pub fn added_line(id: i64, level: &str, category: Option<&str>, text: &str) -> String {
    format!(
        "  <added id=\"{id}\" level=\"{}\"{}>{}</added>",
        escape_attr(level),
        category_attribute(category),
        escape_content(text)
    )
}

pub fn removed_line(id: i64, level: &str) -> String {
    format!("  <removed id=\"{id}\" level=\"{}\"/>", escape_attr(level))
}

pub fn superseded_line(id: i64, level: &str, by: i64) -> String {
    format!(
        "  <superseded id=\"{id}\" level=\"{}\" by=\"{by}\"/>",
        escape_attr(level)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory(id: i64, category: &str, content: &str, importance: i32) -> StoredMemory {
        StoredMemory {
            id,
            project_path: "pj".into(),
            category: category.into(),
            content: content.into(),
            importance: Some(importance),
            status: "active".into(),
            ..StoredMemory::default()
        }
    }

    #[test]
    fn blocks_group_by_category_in_the_profiles_order() {
        let block = render_block(
            &[
                memory(3, "NAMING", "snake case", 50),
                memory(1, "PROJECT_RULES", "never <push>", 90),
                memory(2, "PROJECT_RULES", "ask first", 80),
            ],
            "project-memory",
            Categories::bundled(),
        );
        assert_eq!(
            block,
            "<project-memory>\n<PROJECT_RULES>\n#1: never &lt;push&gt;\n#2: ask first\n</PROJECT_RULES>\n<NAMING>\n#3: snake case\n</NAMING>\n</project-memory>"
        );
    }

    /// The groups follow the session profile's order, not a fixed list.
    #[test]
    fn a_profile_that_ranks_its_facts_differently_orders_the_groups_its_way() {
        let mut profile = crate::memory_profile::bundled_swe().unwrap();
        // Reverse the coding profile's fact order.
        for category in profile.body["categories"].as_array_mut().unwrap() {
            if category["stream"] == "fact" {
                let order = category["render_order"].as_i64().unwrap();
                category["render_order"] = (10 - order).into();
            }
        }
        let reversed = Categories::of_profile(&profile);
        let memories = [
            memory(1, "PROJECT_RULES", "first in the coding profile", 50),
            memory(2, "NAMING", "last in the coding profile", 50),
        ];
        assert_eq!(
            render_block(&memories, "project-memory", &reversed),
            "<project-memory>\n<NAMING>\n#2: last in the coding profile\n</NAMING>\n<PROJECT_RULES>\n#1: first in the coding profile\n</PROJECT_RULES>\n</project-memory>"
        );
        assert!(
            render_block(&memories, "project-memory", Categories::bundled())
                .starts_with("<project-memory>\n<PROJECT_RULES>")
        );
    }

    /// An older name, a category about the user and another profile's tag
    /// come after the profile's fact categories, by name.
    #[test]
    fn tags_the_profile_files_no_facts_under_come_last_by_name() {
        let block = render_block(
            &[
                memory(1, "WORKFLOW_RULES", "older", 50),
                memory(2, "PREFERENCES", "about the user", 50),
                memory(3, "ARCHITECTURE", "fact", 50),
                memory(4, "PEOPLE", "another profile", 50),
                memory(5, "CONSTRAINTS", "fact", 50),
            ],
            "workspace-memory",
            Categories::bundled(),
        );
        let groups: Vec<&str> = block
            .lines()
            .filter(|line| line.starts_with('<') && !line.starts_with("</"))
            .skip(1)
            .collect();
        assert_eq!(
            groups,
            [
                "<ARCHITECTURE>",
                "<CONSTRAINTS>",
                "<PEOPLE>",
                "<PREFERENCES>",
                "<WORKFLOW_RULES>"
            ]
        );
    }

    #[test]
    fn profile_lines_carry_their_id_and_drop_the_user_prefix() {
        assert_eq!(
            render_profile(&[(7, "User prefers short answers")], "user-profile"),
            "<user-profile>\n#7: Prefers short answers\n</user-profile>"
        );
    }
}
