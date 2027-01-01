//! The user document Setup can write without carrying over plugin credentials.

use serde_json::{json, Value};
use subc_client_rs::config::{parse_layer, Layer, ValidationContext};

use super::{Left, Manages, Reason, SafeText};
use crate::config::{convert, edit, review};

const KEY_SECTIONS: [&str; 3] = ["embedding", "rerank", "rerank_backend"];

/// Keep the document Setup writes in agreement with what the report says the
/// apps should do. Full management is the default, so it needs no new key.
pub(super) fn set_own_chats(document: &mut Value, manages: Manages) {
    let choice = match manages {
        Manages::Context => return,
        Manages::Head => "memories",
        Manages::Nothing => "nothing",
    };
    document["own_chats"]["manage"] = json!(choice);
}

/// The document is there for every file, also one without a plugin setting:
/// beside the plugin's old store the module leaves the shared file alone
/// (`rewrite_file`), so without a document of its own nothing in it would count.
pub(super) fn document(user: &Value, safety: &SafeText<'_>) -> (Value, Vec<Left>) {
    let (edits, mut notes) = convert::plan_for_report(user);
    // The parsed input has unique members. Reuse the text editor's conversion
    // so the handover and the in-place rewrite apply the same edits.
    let Ok(converted) = edit::apply(&user.to_string(), &edits) else {
        return (json!({}), vec![left("settings".into())]);
    };
    let mut document = crate::config::jsonc::parse(&converted).value;
    for section in KEY_SECTIONS {
        if let Some(fields) = document.get_mut(section).and_then(Value::as_object_mut) {
            // Only a structured vault reference (or explicit `none`) can
            // travel with the settings. `keys` reports unresolved credentials.
            if fields
                .get("api_key")
                .is_some_and(|key| !convert::api_key_choice(key))
            {
                fields.remove("api_key");
            }
        }
    }
    scrub(&mut document, "", safety, &mut notes.rejected);
    let context = ValidationContext::new(crate::MODULE_ID, None);
    // The converter has the schema's limits, so this normally finds nothing.
    // A value that only one of the two accepts must still be named, not lost.
    while let Err(refusal) = review::schema().validate_layer(Layer::User, &document, &context) {
        // The validator reports one problem at a time. Drop that member, not
        // its valid siblings. An invalid array is dropped as a single value.
        let Some(removed) = remove(&mut document, &refusal.path) else {
            return (json!({}), vec![left("settings".into())]);
        };
        notes.rejected.insert(removed);
    }

    let left = notes
        .rejected
        .iter()
        // `keys` asks for these; they aren't settings that get lost.
        .filter(|path| {
            !KEY_SECTIONS
                .iter()
                .any(|section| **path == format!("/{section}/api_key"))
        })
        .filter_map(|path| {
            let mut path = path.as_str();
            loop {
                if let Some(source) = notes.origins.get(path) {
                    path = source;
                    break;
                }
                if user.pointer(path).is_some() {
                    break;
                }
                path = path.rsplit_once('/')?.0;
            }
            let name = edit::keys(path).ok()?.join(".");
            (!name.is_empty() && safety.allows(&name)).then_some(name)
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .map(left)
        .collect();
    (document, left)
}

fn left(setting: String) -> Left {
    Left {
        setting,
        reason: Reason::NoCounterpart,
        project_id: None,
        value: None,
    }
}

fn scrub(
    value: &mut Value,
    parent: &str,
    safety: &SafeText<'_>,
    rejected: &mut std::collections::BTreeSet<String>,
) {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|name, value| {
            // A credential can be pasted into a free-form name as well as a
            // value. Never echo that name, even in the omissions list.
            if !safety.allows(name) {
                return false;
            }
            let path = edit::child(parent, name);
            if value.is_object() {
                scrub(value, &path, safety, rejected);
            } else if unsafe_value(value, safety) {
                rejected.insert(path);
                return false;
            }
            true
        });
    }
}

fn unsafe_value(value: &Value, safety: &SafeText<'_>) -> bool {
    match value {
        Value::String(text) => {
            safety.credential(text) || ["{env:", "{file:"].iter().any(|token| text.contains(token))
        }
        Value::Array(values) => values.iter().any(|item| unsafe_value(item, safety)),
        Value::Object(fields) => fields
            .iter()
            .any(|(name, value)| !safety.allows(name) || unsafe_value(value, safety)),
        // The validator checks canonical JSON at the root before it visits
        // fields. Use the same numeric rule here to identify the actual member.
        Value::Number(_) => parse_layer(format!(r#"{{"number":{value}}}"#).as_bytes()).is_err(),
        _ => false,
    }
}

fn remove(document: &mut Value, pointer: &str) -> Option<String> {
    let mut current = document;
    let mut path = String::new();
    let keys = edit::keys(pointer).ok()?;
    for (index, key) in keys.iter().enumerate() {
        let members = current.as_object_mut()?;
        path = edit::child(&path, key);
        if index + 1 == keys.len() || !members.get(key)?.is_object() {
            return members.remove(key).map(|_| path);
        }
        current = members.get_mut(key)?;
    }
    None
}
