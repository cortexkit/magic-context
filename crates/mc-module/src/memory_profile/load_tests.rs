use super::*;

#[test]
fn keeper_interface_declares_its_prompt_roles_frames_and_fills() {
    let keeper = interface("keeper").unwrap();
    assert_eq!(keeper.roles, ["system", "user"]);
    assert!(keeper.optional.is_empty());
    assert!(keeper.settings.is_empty());
    assert_eq!(keeper.frames, ["keeper.input", "keeper.output-contract"]);
    assert_eq!(
        task_fills("keeper").unwrap(),
        ["projectIdentity", "keeper.tools", "keeper.lines"]
    );
    assert_eq!(task_input("keeper", "user"), Some("dreamer/keeper.input"));
    assert_eq!(task_input("keeper", "system"), None);
    assert_eq!(
        task_contract("keeper"),
        Some("dreamer/keeper.output-contract")
    );
    assert!(input_frames().contains("dreamer/keeper.input"));
    assert!(output_contracts().contains("dreamer/keeper.output-contract"));
}

#[test]
fn coding_pack_replaces_mapping_and_verification_with_keeper() {
    use serde_json::json;

    let profile = crate::memory_profile::bundled_swe().unwrap();
    assert_eq!(profile.version, "1.3.0");
    let tasks = list(&profile.body, "tasks");
    for removed in ["map-memories", "verify", "verify-broad"] {
        assert!(tasks.iter().all(|task| task["kind"] != removed));
    }
    let keeper = tasks
        .iter()
        .find(|task| task["id"] == "swe:keeper")
        .unwrap();
    assert_eq!(keeper["kind"], "keeper");
    assert_eq!(keeper["enabled"], true);
    assert_eq!(keeper["reads"], json!(["memory-pool", "repo-files", "git"]));
    assert_eq!(
        keeper["evidence"],
        json!(["repo-files", "git", "memory-pool"])
    );
    assert_eq!(
        keeper["actions"],
        json!([
            "mark-verified",
            "update",
            "archive",
            "merge",
            "shorten",
            "set-end-condition",
            "propose"
        ])
    );
    assert_eq!(
        keeper["categories"],
        json!([
            "swe:project-rules",
            "swe:architecture",
            "swe:constraints",
            "swe:config-values",
            "swe:naming",
            "swe:engineering-practice",
            "swe:dev-environment"
        ])
    );
    assert_eq!(
        keeper["prompts"],
        json!({
            "system": "dreamer/swe:keeper/system",
            "user": "dreamer/swe:keeper/user",
        })
    );
}
