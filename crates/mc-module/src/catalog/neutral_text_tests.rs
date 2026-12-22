use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path};

use regex::Regex;
use serde_json::{json, Value};

use super::{catalog_answer, definition, lab_answer_bytes, tests::example_catalog_config};

struct Audit {
    forbidden: Regex,
    matches: BTreeSet<String>,
}

impl Audit {
    fn text(&mut self, tool: &str, field: &str, text: &str) {
        let hits: BTreeSet<_> = self
            .forbidden
            .find_iter(text)
            .map(|hit| hit.as_str())
            .collect();
        if !hits.is_empty() {
            self.matches.insert(format!("{tool} {field}: {hits:?}"));
        }
    }

    fn fields(&mut self, tool: &str, path: &str, node: &Value, keys: &[&str]) {
        match node {
            Value::Object(object) => {
                for (key, value) in object {
                    let field = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    if let Some(text) = value.as_str().filter(|_| keys.contains(&key.as_str())) {
                        self.text(tool, &field, text);
                    }
                    self.fields(tool, &field, value, keys);
                }
            }
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    self.fields(tool, &format!("{path}[{i}]"), item, keys);
                }
            }
            _ => {}
        }
    }

    fn catalog(&mut self, answer: &Value) {
        for tool in answer["tools"].as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            self.fields(name, "", tool, &["description", "title"]);
            if let Some(tags) = tool["capabilities"].as_array() {
                for tag in tags {
                    let tag = tag.as_str().unwrap();
                    self.fields(
                        name,
                        &format!("capability_guides[{tag}]"),
                        &answer["capability_guides"][tag],
                        &["title", "summary"],
                    );
                }
            }
        }
    }

    fn packs(&mut self, root: &Path) {
        for entry in fs::read_dir(root).unwrap() {
            let dir = entry.unwrap().path();
            let manifest = dir.join("ck.json");
            if !manifest.is_file() {
                continue;
            }
            let pack: Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
            let source = format!("ctx_memory ({})", pack["name"].as_str().unwrap());
            let body = &pack["body"];
            self.fields(&source, "main_agent", &body["main_agent"], &["content"]);
            self.fields(
                &source,
                "categories",
                &body["categories"],
                &[
                    "tag",
                    "title",
                    "description",
                    "definition",
                    "test",
                    "routing_question",
                    "guidance_hint",
                    "guidance_hint_light",
                ],
            );
            // Check the pack's main-agent documents, not the separate background
            // task and summarizer prompts that do not supply tool copy.
            if let Some(prompts) = body["prompts"].as_object() {
                for (name, document) in prompts
                    .iter()
                    .filter(|(name, _)| name.starts_with("main-agent/"))
                {
                    for section in document["sections"].as_array().unwrap() {
                        if let Some(file) = section["file"].as_str() {
                            let path = Path::new(file);
                            assert!(
                                path.components()
                                    .all(|part| matches!(part, Component::Normal(_))),
                                "{source} {name} has a non-relative file reference: {file:?}"
                            );
                            self.text(&source, file, &fs::read_to_string(dir.join(path)).unwrap());
                        }
                    }
                    self.fields(&source, name, document, &["text", "description", "title"]);
                }
            }
        }
    }
}

#[test]
fn shipped_tool_text_is_host_and_project_neutral() {
    let mut audit = Audit {
        // A forward-slash drive path must end at a path delimiter. The text
        // format's U:/A: role markers are not paths.
        forbidden: Regex::new(r#"(?ix)
            \b(?:OpenCode|Oh\s+My\s+Pi|OMP|Pi|Claude\s+Code|Tauri|dreamer|historian|Broca|Thalamus)\b
            | ~/ | /Users/ | /home/ | \b[a-z]:\\
            | \b[a-z]:/[^:\s`"'<>()]*(?:$|[\s`"'<>()])
        "#).unwrap(),
        matches: BTreeSet::new(),
    };
    for example in [
        "OpenCode",
        "oh my pi",
        "OMP",
        "Pi",
        "Claude Code",
        "~/notes",
        "/Users/example",
        "/home/example",
        r"C:\notes",
        "C:/notes",
        "Tauri",
        "dreamer",
        "historian",
        "Broca",
        "Thalamus",
    ] {
        assert!(audit.forbidden.is_match(example), "missed {example:?}");
    }
    assert!(!audit
        .forbidden
        .is_match("Magic Context, compaction, pipes, and U:/A: lines"));

    let mut config = example_catalog_config();
    let presets: BTreeSet<_> = definition()
        .preset_tools
        .values()
        .flat_map(|roles| roles.keys())
        .chain(definition().preset_aliases.keys())
        .map(String::as_str)
        .chain(["dreamer"])
        .collect();
    for preset in presets {
        for compacting in [false, true] {
            for tool_descs in ["full", "concise"] {
                for smart_notes_enabled in [false, true] {
                    config.smart_notes_enabled = smart_notes_enabled;
                    let request = json!({"preset": preset, "params": {"tool_descs": tool_descs, "compacting": compacting}});
                    audit.catalog(&catalog_answer(&request, &config).unwrap());
                }
            }
        }
    }
    // Lab and keeper children supply their own tool definitions for the dreamer preset.
    for tools in crate::dreamer::lab::tool_text_variants() {
        let bytes = lab_answer_bytes(&json!({"preset": "dreamer"}), &tools).unwrap();
        audit.catalog(&serde_json::from_slice(&bytes).unwrap());
    }
    for (name, text) in crate::memory_profile::FRAMES {
        if let Some((tool, field)) = name
            .strip_prefix("main-agent/")
            .and_then(|name| name.split_once('.'))
        {
            if field.starts_with("description") {
                audit.text(tool, field, text);
            }
        }
    }
    audit.packs(&Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles"));
    assert!(
        audit.matches.is_empty(),
        "non-neutral tool text:\n{}",
        audit.matches.into_iter().collect::<Vec<_>>().join("\n")
    );
}
