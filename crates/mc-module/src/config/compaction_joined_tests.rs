use std::fs;

use serde_json::json;

use crate::config::{
    catalog_config_for_test,
    test_support::{rewrite_config, temp_config},
    Loader,
};

const OPUS: &str = "anthropic/claude-opus-5-5";

#[test]
fn a_config_with_compaction_enabled_loads_logs_its_scope_once_and_keeps_ctx_reduce() {
    let root = temp_config("compaction-retired");
    let user = root.join("user.jsonc");
    let loader = Loader::with_user_path(user.clone());
    let mut lines = Vec::new();
    for (tick, value) in [(1, "false"), (2, "true"), (3, "false")] {
        rewrite_config(
            &user,
            &format!(
                r#"{{"execute_threshold_percentage": 80, "compaction": {{"enabled": {value}}}}}"#
            ),
            tick,
        );
        let settings = loader.read_with_warning_for_test(&user, &mut |line| lines.push(line));
        assert_eq!(settings.unwrap()["execute_threshold_percentage"], 80);
        assert_eq!(
            loader
                .resolve(None, OPUS, 100_000)
                .execute_threshold_percentage,
            80.0
        );
    }
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].ends_with(
            "compaction.enabled only affects your own chats when set in your personal settings; Magic Context always shortens long chats for agents"
        ),
        "{lines:?}"
    );
    // The catalog no longer reads the key: `ctx_reduce` follows the preset.
    let off = catalog_config_for_test(Some(&json!({"compaction": {"enabled": false}})), &[], &user);
    assert_eq!(off, catalog_config_for_test(None, &[], &user));
    let served = crate::catalog::served_tools(
        crate::catalog::Preset::Head,
        true,
        &serde_json::Map::new(),
        &off,
    );
    assert!(served.iter().any(|tool| tool.name == "ctx_reduce"));
    fs::remove_dir_all(root).unwrap();
}
