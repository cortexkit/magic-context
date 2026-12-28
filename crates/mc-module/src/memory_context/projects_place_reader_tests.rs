use serde_json::{json, Value};

use crate::memory_context::{
    decode_reply, project_registry, ContextAnswer, FleetPlacement, ProjectContext,
};
use crate::summary::run::session_class_tests::Client;
use cortexkit_role_compaction::read::SessionRef;

macro_rules! recording {
    ($file:literal) => {
        include_str!(concat!(
            "../../testdata/entorhinal-projects-place-v1-nodoc/",
            $file
        ))
    };
}

fn client(reply: &Value) -> Client {
    let mut client = Client::new(false);
    client.entorhinal = Some(reply.clone());
    client
}

#[tokio::test]
async fn projects_place_replies_decode_on_their_readers() {
    let identity = SessionRef::new("magic-context", "mock", "projects-place");
    let mut counts = (0, 0, 0);
    for contents in [
        recording!("create-workspace.json"),
        recording!("field-notes.json"),
        recording!("folder-writes.json"),
        recording!("list.json"),
        recording!("rootless-projects.json"),
        recording!("shared-folder-removal.json"),
    ] {
        let rows: Vec<Value> = serde_json::from_str(contents).unwrap();
        for row in rows {
            let reply = &row["reply"];
            let case = row["case"].as_str().unwrap();
            match row["request"]["method"].as_str().unwrap() {
                "context.project" => {
                    assert!(reply["result"].get("document").is_none(), "{case}");
                    let ContextAnswer::Answer(project) =
                        decode_reply::<ProjectContext>(&serde_json::to_vec(reply).unwrap())
                    else {
                        panic!("project reply did not decode: {case}");
                    };
                    let expected = match case {
                        "domain" => ("pj-atlas", Some("@example/atlas-domain")),
                        "field-notes-domain" => ("pj-notes", None),
                        _ => panic!("unexpected project case: {case}"),
                    };
                    assert_eq!(project.project_id.as_deref(), Some(expected.0));
                    assert_eq!(project.domain.as_deref(), expected.1);
                    counts.0 += 1;
                }
                "enumerate" => {
                    // The recordings use Unix roots, which aren't absolute on Windows,
                    // and the registry reader refuses a reply with a relative approved
                    // root. Give them a Windows root there instead.
                    let reply = if cfg!(windows) {
                        serde_json::from_str(
                            &reply
                                .to_string()
                                .replace("\"/fixture/", "\"C:\\\\fixture\\\\"),
                        )
                        .unwrap()
                    } else {
                        reply.clone()
                    };
                    let client = client(&reply);
                    let list = crate::workspace_members::enumerate(&client, &identity, None)
                        .await
                        .unwrap_or_else(|| panic!("workspace list did not decode: {case}"));
                    let roots = project_registry::read(&client)
                        .await
                        .unwrap_or_else(|error| {
                            panic!("registry list did not decode: {case}: {error}")
                        });
                    if case == "list" {
                        assert_eq!(list.workspaces[0].workspace_id, "wk-studio");
                        let atlas = if cfg!(windows) {
                            r"C:\fixture\atlas"
                        } else {
                            "/fixture/atlas"
                        };
                        assert_eq!(roots.for_project("pj-atlas"), [atlas]);
                        assert!(roots.for_project("pj-notes").is_empty());
                    }
                    assert_eq!(
                        *client.entorhinal_calls.lock().unwrap(),
                        [
                            row["request"].clone(),
                            json!({"method": "enumerate", "params": {}})
                        ]
                    );
                    counts.1 += 1;
                }
                "agent.fleet_identity" => {
                    let client = client(reply);
                    let workspace_head = FleetPlacement::default()
                        .at_setup(&client, &identity, "agent_0000000000000010")
                        .await
                        .expect("the fleet names a workspace head");
                    assert_eq!(workspace_head.workspace, "wk-studio");
                    let project_heads =
                        crate::docs_proposals::heads::lookup(&client).await.unwrap();
                    assert_eq!(
                        project_heads.unique_head("pj-atlas"),
                        Some("agent_0000000000000001")
                    );
                    counts.2 += 1;
                }
                // This module does not read the management writes or standalone pack reply.
                _ => {}
            }
        }
    }
    assert_eq!(counts, (2, 11, 1));
}
