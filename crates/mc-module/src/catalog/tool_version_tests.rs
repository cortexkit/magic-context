use super::*;

// The version recorded when each model-facing definition last changed.
const RECORDED: &[(&str, ToolVersion, &str)] = &[
    (
        "ctx_expand",
        ToolVersion::new(1, 0, 0),
        "e3b8f39abe4fc3a97a9c11c795187606a942f6da0e206064a4c4c176d7e2476f",
    ),
    (
        "ctx_keep",
        ToolVersion::new(1, 0, 0),
        "9d0b262911591e6fea8263b5d68253cf28837401a092ed1e8c5ba43d9cadb99a",
    ),
    (
        "ctx_memory",
        ToolVersion::new(1, 1, 0),
        "d00e7ff8ff0eb9fd610430e2f6ca2872c44536860e96803efd9dfc656f9e46b4",
    ),
    (
        "ctx_note",
        ToolVersion::new(1, 0, 0),
        "15ecb20831e1687ebea34905fbf356973f4b903e1d859ead73c187c75cdd19c9",
    ),
    (
        "ctx_reduce",
        ToolVersion::new(1, 0, 0),
        "c14be88e12b61e82e8ebaaba502441c344beedacc5f953dc47ede54cc72841b1",
    ),
    (
        "ctx_search",
        ToolVersion::new(1, 0, 0),
        "29be8228414a570c8b118b43905a28c6841d986e8e86de7c226ed0edf7a5e71b",
    ),
];

#[test]
fn every_tool_variant_is_versioned_and_model_visible_changes_require_a_bump() {
    // Test the build's own wording, not a local override, host, or memory pack.
    let mut config = CatalogConfig {
        smart_notes_enabled: false,
        user_commands: false,
        memory_enabled: true,
        local_project_memory: false,
        dreamer_runnable: false,
        caveman_text_compression: false,
        language: None,
        surface_default: Surface::Full,
        surface_models: BTreeMap::new(),
        guidance_override: None,
        tool_descriptions: BTreeMap::new(),
        disabled_tools: Vec::new(),
    };
    let mut variants: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut presets: BTreeSet<_> = definition()
        .preset_tools
        .values()
        .flat_map(|presets| presets.keys().map(String::as_str))
        .collect();
    presets.insert("dreamer");
    for preset in std::iter::once(None).chain(presets.into_iter().map(Some)) {
        for compacting in [false, true] {
            for surface in [Surface::Full, Surface::Light] {
                for smart_notes in [false, true] {
                    config.surface_default = surface;
                    config.smart_notes_enabled = smart_notes;
                    let mut request = json!({"params": {"compacting": compacting}});
                    if let Some(preset) = preset {
                        request["preset"] = json!(preset);
                    }
                    let answer = catalog_answer(&request, &config).unwrap();
                    for tool in answer["tools"].as_array().unwrap() {
                        let name = tool["name"].as_str().unwrap();
                        let version = tool_version(definition().tool(name).unwrap());
                        assert_eq!(tool["version"], json!(version), "{name}: {request}");
                        variants.entry(name.into()).or_default().push(json!({
                            "preset": preset,
                            "surface": surface.as_str(),
                            "compacting": compacting,
                            "smart_notes": smart_notes,
                            "description": tool["description"],
                            "input_schema": tool["input_schema"],
                        }));
                    }
                }
            }
        }
    }
    let names = |rows: &[(&str, ToolVersion)]| {
        rows.iter()
            .map(|(name, _)| name.to_string())
            .collect::<BTreeSet<_>>()
    };
    let served: BTreeSet<_> = variants.keys().cloned().collect();
    assert_eq!(served, names(TOOL_VERSIONS));
    assert_eq!(
        served.len(),
        TOOL_VERSIONS.len(),
        "duplicate version entries"
    );
    assert_eq!(served.len(), RECORDED.len(), "record one row for each tool");
    let mut updates = Vec::new();
    for (name, old_version, old_digest) in RECORDED {
        let version = tool_version(definition().tool(name).unwrap());
        let digest = sha256_hex_bytes(&jcs_bytes(&json!(variants.remove(*name).unwrap())).unwrap());
        assert!(
            version >= *old_version,
            "{name}: do not lower {old_version} to {version}"
        );
        if digest != *old_digest {
            let bumped = (version.major, version.minor) > (old_version.major, old_version.minor);
            updates.push(format!(
                "{name}: {old_version} -> {version}, new digest {digest}. {}",
                if bumped {
                    "Copy the new version and digest into RECORDED."
                } else {
                    "Raise the middle number for changed text or optional arguments. Raise the first only for a change in meaning, after talking to the owner. Then rerun this test and copy the new version and digest into RECORDED."
                }
            ));
        }
    }
    assert!(
        updates.is_empty(),
        "Tool definitions changed:\n{}",
        updates.join("\n")
    );
}
