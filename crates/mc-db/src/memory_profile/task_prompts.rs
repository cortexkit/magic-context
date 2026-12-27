//! Prompt lookup and document rendering shared by pack checks and nightly runs.

use serde_json::Value;

use super::{render, Profile, FRAMES};

pub(crate) const VERIFY: &str = "verify";
pub(crate) const VERIFY_BROAD: &str = "verify-broad";

/// A task's system prompt and message, rendered from `profile`: the
/// documents [`run_document`] names for the system role and for prompt role
/// `user`. `inputs` fills Magic Context's frames by name
/// (`dreamer/classify-memories.input`) in place of their sample shape:
/// exactly the one frame task kind `kind` lists for role `user`
/// ([`crate::memory_profile::task_input`]). `values` fills the documents'
/// runtime markers (`projectIdentity`): exactly the names the kind lists
/// ([`crate::memory_profile::task_fills`]). A pack's check renders its
/// documents with the same frame and names filled. Text that still holds a
/// marker afterwards is refused: a model is never sent an unfilled slot.
/// The check runs before the inputs go in, so a memory whose own text
/// contains `⟦` is sent as written.
pub(crate) fn task_prompts(
    profile: &Profile,
    kind: &str,
    task_id: &str,
    user: &str,
    inputs: &[(&str, &str)],
    values: &[(&str, &str)],
) -> Result<(String, String), String> {
    let document = |role: &str| {
        run_document(kind, task_id, &Value::Null, role)
            .ok_or_else(|| format!("a {kind} run reads the documents its task declares"))
    };
    document_prompts(
        profile,
        kind,
        user,
        &document("system")?,
        &document(user)?,
        inputs,
        values,
    )
}

/// The prompt document a run of task `task_id`, of kind `kind`, reads for
/// prompt role `role` (`system`, `user`, `user_without_diff`), when its
/// declaration names `prompts`. The verify kinds read the documents their
/// declaration names; every other kind reads the documents named after its
/// task id (`dreamer/<task id>/system`, `dreamer/<task id>/user`), whatever
/// its declaration names. `None` for a role a verify task does not declare.
/// A memory pack's check asks this same lookup which documents a task
/// reads.
pub(crate) fn run_document(
    kind: &str,
    task_id: &str,
    prompts: &Value,
    role: &str,
) -> Option<String> {
    if kind == VERIFY || kind == VERIFY_BROAD {
        prompts[role].as_str().map(str::to_owned)
    } else {
        Some(format!("dreamer/{task_id}/{role}"))
    }
}

/// [`task_prompts`] for documents named in full, for a task whose
/// declaration names prompt documents of another task (`swe:verify-broad`
/// runs under `dreamer/swe:verify/system`). `role` is the prompt role of
/// `user`.
pub(crate) fn document_prompts(
    profile: &Profile,
    kind: &str,
    role: &str,
    system: &str,
    user: &str,
    inputs: &[(&str, &str)],
    values: &[(&str, &str)],
) -> Result<(String, String), String> {
    // A run fills exactly the frame and the names its kind lists, so a
    // document that renders when a pack is checked renders when the task
    // runs.
    let listed = crate::memory_profile::task_fills(kind)
        .ok_or_else(|| format!("{kind} is not a task kind a memory pack may declare"))?;
    let frames: Vec<&str> = inputs.iter().map(|(name, _)| *name).collect();
    let frame = crate::memory_profile::task_input(kind, role);
    if frame.is_none_or(|frame| frames != [frame]) {
        return Err(format!(
            "a {kind} run fills the frames {frames:?} for its {role} document, but its kind lists {:?}",
            frame.into_iter().collect::<Vec<_>>()
        ));
    }
    let mut filled: Vec<&str> = values.iter().map(|(name, _)| *name).collect();
    filled.sort_unstable();
    let mut expected = listed.to_vec();
    expected.sort_unstable();
    if filled != expected {
        return Err(format!(
            "a {kind} run fills the markers {filled:?}, but its kind lists {expected:?}"
        ));
    }
    // Each frame first holds a placeholder no profile text or frame can
    // contain (a private-use character), replaced by the real input once
    // the markers are checked. A frame's text ends with one newline that is
    // not part of its text; a frame that ends with a blank line keeps it
    // after the input, so the next section stays apart from it.
    let placeholders: Vec<String> = (0..inputs.len())
        .map(|index| format!("\u{E000}input {index}\u{E000}"))
        .collect();
    let slots: Vec<String> = inputs
        .iter()
        .zip(&placeholders)
        .map(|((name, _), placeholder)| {
            let frame = FRAMES
                .iter()
                .find(|(frame, _)| frame == name)
                .map_or("\n", |(_, text)| text);
            let ending = &frame[frame.trim_end_matches('\n').len()..];
            let ending = if ending.is_empty() { "\n" } else { ending };
            format!("{placeholder}{ending}")
        })
        .collect();
    // Every frame the run may place: its own input frame and output
    // contract, but no other run's input frame or other kind's contract,
    // which would be sent as unfilled sample text or ask the model for a
    // reply this run's parser does not read. Rendering a document that
    // places one is refused ("MC frame … not found").
    let mut frames: Vec<(&str, &str)> = crate::memory_profile::run_frames(kind, role)
        .ok_or_else(|| format!("a {kind} run renders no {role} document"))?;
    for ((name, _), slot_text) in inputs.iter().zip(&slots) {
        let slot = frames
            .iter_mut()
            .find(|(frame, _)| frame == name)
            .ok_or_else(|| format!("no frame {name}"))?;
        slot.1 = slot_text;
    }
    let fill = |document: &str| -> Result<String, String> {
        let mut text =
            render(profile, document, &frames).map_err(|refusal| format!("{refusal:?}"))?;
        for (name, value) in values {
            text = text.replace(&format!("⟦{name}⟧"), value);
        }
        if let Some(at) = text.find('⟦') {
            let marker: String = text[at..].chars().take_while(|c| *c != '⟧').collect();
            return Err(format!("{document}: {marker}⟧ is not filled"));
        }
        for ((_, input), placeholder) in inputs.iter().zip(&placeholders) {
            text = text.replace(
                placeholder.as_str(),
                input.strip_suffix('\n').unwrap_or(input),
            );
        }
        Ok(text)
    };
    Ok((fill(system)?, fill(user)?))
}
