use serde_json::{json, Value};

/// An `enumerate` answer listing `workspaces` (id, name) and `projects`
/// (id, name, workspace id, reference kind).
pub fn answer(workspaces: &[(&str, &str)], projects: &[(&str, &str, Option<&str>, &str)]) -> Value {
    json!({"result": {
        "workspaces": workspaces.iter().map(|(id, name)| json!({"workspaceId": id, "name": name, "root": null})).collect::<Vec<_>>(),
        "projects": projects.iter().map(|(id, name, workspace, kind)| {
            let mut project = json!({"projectId": id, "name": name, "roots": [], "implicit": false, "refKind": kind});
            if let Some(workspace) = workspace {
                project["workspaceId"] = json!(workspace);
            }
            project
        }).collect::<Vec<_>>(),
        "generation": 1,
        "incarnation": "inc-1",
    }})
}
