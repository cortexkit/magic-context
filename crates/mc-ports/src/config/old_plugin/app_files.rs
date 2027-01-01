use super::*;

/// Report each selected app's own legacy file, with one shared settings proposal.
pub fn report_for_app_files(files: &[(App, Option<&Value>)], projects: &[Project<'_>]) -> Report {
    let safety = SafeText::new(files.iter().filter_map(|(_, file)| *file), projects);
    let empty = json!({});
    let mut reports = App::ALL.into_iter().filter_map(|app| {
        let (_, file) = files.iter().find(|(candidate, _)| *candidate == app)?;
        Some((
            *file,
            report_with_safety(file.unwrap_or(&empty), projects, &[app], &safety),
        ))
    });
    let Some((mut authored, mut combined)) = reports.next() else {
        return report_with_safety(&empty, projects, &[], &safety);
    };
    if let Some((mut other_file, mut other)) = reports.next() {
        if authored.is_none() && other_file.is_some() {
            std::mem::swap(&mut authored, &mut other_file);
            std::mem::swap(&mut combined, &mut other);
        }
        if let (Some(first), Some(second)) = (authored, other_file) {
            merge_shared(&mut combined, &mut other, first, second);
        }
        combined.choices.apps.append(&mut other.choices.apps);
        combined.choices.apps.sort_by_key(|app| app.app);
        combined.nightly.append(&mut other.nightly);
        combined.nightly.sort_by_key(|night| night.app);
        combined
            .choices
            .projects
            .append(&mut other.choices.projects);
        combined
            .choices
            .projects
            .sort_by(|a, b| (&a.project_id, a.app).cmp(&(&b.project_id, b.app)));
        extend_unique(&mut combined.choices.left, other.choices.left);
    }
    combined
}

fn extend_unique<T: PartialEq>(out: &mut Vec<T>, rest: Vec<T>) {
    for item in rest {
        if !out.contains(&item) {
            out.push(item);
        }
    }
}

fn conflict(left: &mut Vec<Left>, setting: &str) {
    notice(left, setting.into(), Reason::FoldersDisagree, None);
}

fn merge_shared(first: &mut Report, second: &mut Report, a: &Value, b: &Value) {
    extend_unique(&mut first.left, std::mem::take(&mut second.left));
    extend_unique(&mut first.lost, std::mem::take(&mut second.lost));
    extend_unique(&mut first.keys, std::mem::take(&mut second.keys));
    first.manages = first.manages.max(second.manages);
    if first.manages != Manages::Context {
        // The stricter choice replaces either app's value; it is not a
        // setting to drop on disagreement like the ones merged below.
        second.settings.as_object_mut().unwrap().remove("own_chats");
    }
    merge_settings(&mut first.settings, &second.settings, "", &mut first.left);
    settings::set_own_chats(&mut first.settings, first.manages);

    // When legacy files disagree, report the conflict and use the more
    // restrictive value for the required manages and summaries fields.
    for (name, x, y) in [
        ("enabled", a["enabled"] != false, b["enabled"] != false),
        (
            "compaction.enabled",
            a["compaction"]["enabled"] != false,
            b["compaction"]["enabled"] != false,
        ),
        (
            "historian.disable",
            a["historian"]["disable"] == true,
            b["historian"]["disable"] == true,
        ),
    ] {
        if x != y {
            conflict(&mut first.left, name);
        }
    }
    first.summaries &= second.summaries;
    if first.nightly[0].on != second.nightly[0].on {
        if let Some(fields) = first.settings["dreamer"].as_object_mut() {
            fields.remove("enabled");
        }
        conflict(&mut first.left, "dreamer.enabled");
    }

    if let Some(other) = second.plugin.take() {
        if let Some(plugin) = &mut first.plugin {
            agree(
                &mut plugin.prompt.guidance,
                other.prompt.guidance,
                "system_prompt_injection.enabled",
                &mut first.left,
            );
            agree(
                &mut plugin.prompt.skip_signatures,
                other.prompt.skip_signatures,
                "system_prompt_injection.skip_signatures",
                &mut first.left,
            );
            if plugin.pi_subagent_extensions.is_none() {
                plugin.pi_subagent_extensions = other.pi_subagent_extensions;
            }
        } else {
            first.plugin = Some(other);
        }
    }
    if first.plugin.as_ref().is_some_and(|plugin| {
        plugin.prompt.is_empty()
            && plugin.projects.is_empty()
            && plugin.pi_subagent_extensions.is_none()
    }) {
        first.plugin = None;
    }
    first
        .left
        .sort_by(|a, b| (&a.setting, a.reason).cmp(&(&b.setting, b.reason)));
    first.left.dedup();
}

fn agree<T: PartialEq>(a: &mut Option<T>, b: Option<T>, name: &str, left: &mut Vec<Left>) {
    match (a.as_ref(), b) {
        (None, b) => *a = b,
        (Some(a_value), Some(b)) if *a_value != b => {
            *a = None;
            conflict(left, name);
        }
        _ => (),
    }
}

fn merge_settings(a: &mut Value, b: &Value, prefix: &str, left: &mut Vec<Left>) {
    let (Some(a), Some(b)) = (a.as_object_mut(), b.as_object()) else {
        return;
    };
    for (key, b) in b {
        let Some(existing) = a.get_mut(key) else {
            a.insert(key.clone(), b.clone());
            continue;
        };
        let name = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        if existing.is_object() && b.is_object() {
            merge_settings(existing, b, &name, left);
        } else if existing != b {
            a.remove(key);
            conflict(left, &name);
        }
    }
}
