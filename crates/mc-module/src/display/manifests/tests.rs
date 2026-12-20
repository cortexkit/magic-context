use super::*;

use cortexkit_role_tool_provider::{catalog::schema_digest, views::ViewChange};
use serde_json::json;

#[test]
fn first_published_views_remain_servable_and_compatible() {
    let pins: Vec<_> = PUBLISHED.keys().cloned().collect();
    let current: ViewsReply =
        serde_json::from_slice(&answer(&json!({"pins":pins})).unwrap()).unwrap();
    current
        .validate_writer_for(&ViewsRequest::new(pins))
        .unwrap();
    let kept: ViewsReply = serde_json::from_str(include_str!("first_views.json")).unwrap();
    assert_eq!(kept.views.len(), 7);
    for (pin, old) in kept.views {
        let ViewEntry::Manifest(old) = old else {
            panic!("first published view must be a tool: {pin}")
        };
        assert_eq!(old.template_revision, 1, "{pin}");
        assert_eq!(old.record_schema.revision, 1, "{pin}");
        let Some(ViewEntry::Manifest(new)) = current.views.get(&pin) else {
            panic!("retired view: {pin}")
        };
        assert!(
            matches!(
                new.compare_with_kept(&old),
                ViewChange::Same | ViewChange::NewerTemplate
            ),
            "incompatible edit to {pin}"
        );
    }
}

#[test]
fn every_structural_schema_in_the_current_catalog_has_a_view_but_earlier_pins_do_not() {
    let mut rendered = BTreeSet::new();
    for surface in ["full", "concise"] {
        for smart_notes_enabled in [false, true] {
            let mut config =
                crate::config::Config::from(crate::pass::Settings::default()).catalog_config(None);
            config.smart_notes_enabled = smart_notes_enabled;
            for preset in [catalog::Preset::Head, catalog::Preset::Worker] {
                let catalog = catalog::catalog_answer(
                    &json!({"preset":preset.as_str(),"params":{"tool_descs":surface,"compacting":true}}),
                    &config,
                )
                .unwrap();
                for entry in catalog["tools"].as_array().unwrap() {
                    let name = entry["name"].as_str().unwrap();
                    if !matches!(
                        name,
                        "ctx_reduce"
                            | "ctx_keep"
                            | "ctx_expand"
                            | "ctx_search"
                            | "ctx_memory"
                            | "ctx_note"
                    ) {
                        continue;
                    }
                    let digest = schema_digest(&entry["input_schema"]).unwrap();
                    assert_eq!(entry["schema_digest"], digest);
                    let semantics = entry["semantics"].as_u64().unwrap();
                    let pin = SchemaPin::new(name, digest, semantics).encode().unwrap();
                    let manifest = &PUBLISHED
                        .get(&pin)
                        .unwrap_or_else(|| panic!("missing view for {pin}"))
                        .manifest;
                    assert!(manifest.check_pin(&pin).unwrap());
                    for document in manifest.template.as_object().unwrap().values() {
                        assert_eq!(document["reads"], json!([]));
                    }
                    rendered.insert(pin);
                }
            }
        }
    }
    assert_eq!(rendered.len(), 7, "both note variants must be present");

    let earlier: Vec<_> = catalog::pin_report()
        .iter()
        .filter_map(|line| {
            let fields: Vec<_> = line.split(' ').collect();
            (fields[3] == "earlier").then(|| {
                let pin = SchemaPin::new(fields[0], fields[2], fields[1].parse().unwrap());
                assert!(catalog::check_pin(&pin).is_ok(), "{line}");
                pin.encode().unwrap()
            })
        })
        .collect();
    assert_eq!(earlier.len(), 6);
    let views: ViewsReply =
        serde_json::from_slice(&answer(&json!({"pins":earlier})).unwrap()).unwrap();
    assert_eq!(views.views.len(), 6);
    assert!(earlier
        .iter()
        .all(|pin| matches!(views.views.get(pin), Some(ViewEntry::Unknown))));
}
