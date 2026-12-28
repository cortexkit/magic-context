use super::Row;

pub fn row(id: i64, level: &str, tag: &str, content: &str) -> Row {
    Row {
        id,
        level: level.into(),
        owner: match level {
            "global" => "self".into(),
            "workspace" => "1".into(),
            _ => "pj-a".into(),
        },
        category: tag.to_ascii_lowercase(),
        tag: tag.into(),
        content: content.into(),
        until: None,
        importance: Some(50),
        status: "active".into(),
        policy: false,
        critical: false,
        decay_class: None,
        last_seen_at: None,
        verified_at: None,
        expires_at: None,
        overrides: None,
        source_project: None,
        superseded_by: None,
        learned: (None, id),
    }
}
