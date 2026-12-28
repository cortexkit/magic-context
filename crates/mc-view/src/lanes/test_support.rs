use super::*;
use crate::neutral::part;

pub fn entry(ordinal: u64, role: Role, parts: Vec<Part>) -> Entry {
    Entry::new(ordinal, format!("m{ordinal}"), role, 0, parts)
}

pub fn read(tag: u64, output_bytes: u64) -> Part {
    part(
        format!("p{tag}"),
        Some(tag),
        Seal::None,
        PartBody::Tool(
            ToolPart::new(
                format!("c{tag}"),
                "read",
                json!({"path": "b.rs"}),
                ToolStatus::Completed,
            )
            .with_output_bytes(output_bytes),
        ),
    )
}

/// Two identical reads in one message (tags 2 and 3), then reads of
/// 4,000 bytes (1,000 tokens) at tags 4, 5 and 6.
pub fn index() -> Index {
    let text = |tag: u64| {
        part(
            format!("p{tag}"),
            Some(tag),
            Seal::None,
            PartBody::Text { text: "Go.".into() },
        )
    };
    let mut index = Index::default();
    index.extend([
        entry(1, Role::User, vec![text(1)]),
        entry(2, Role::Assistant, vec![read(2, 40), read(3, 40)]),
        entry(3, Role::Assistant, vec![read(4, 4_000)]),
        entry(4, Role::Assistant, vec![read(5, 4_000)]),
        entry(5, Role::Assistant, vec![read(6, 4_000)]),
    ]);
    index
}

pub fn context<'a>(
    index: &'a Index,
    edited: &'a Edited,
    protected_tools: &'a BTreeMap<String, u64>,
) -> Context<'a> {
    Context {
        index,
        edited,
        protected_tools,
        keep_first_message: false,
        signed_floor: None,
    }
}
