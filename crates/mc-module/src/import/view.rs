//! Build the destination view after the run has copied its chat rows.

use std::{collections::BTreeMap, sync::Arc};

use cortexkit_role_compaction::{setup::SetupRequest, view::EditOp, wire::Refusal, Digest};
use serde_json::json;

use super::{
    records::internal,
    run::{FirstView, ViewInputs},
    tags::LegacyDrop,
};
use crate::{config::Config, context_db::ContextDb, route::Route, session::Session};

/// Raw part digests from `session.read` on the installed destination, keyed
/// by message id and then part key. Only replacements require a digest.
pub type PartDigests = BTreeMap<String, BTreeMap<String, Digest>>;

/// Build the view under the destination's Setup conditions. The caller must
/// use the destination's route, not the route of the import caller or the
/// legacy chat. The run owns the destination while its rows are read here.
pub fn build(
    db: Arc<ContextDb>,
    config: &Config,
    route: &Route,
    setup: &SetupRequest,
    digests: &PartDigests,
    input: ViewInputs<'_>,
) -> Result<FirstView, Refusal> {
    let dest = &input.request.destination;
    let project = route.project.as_ref();
    if route.session.runner != dest.runner
        || route.session.harness != dest.harness
        || route.session.session != dest.session
        || project.is_none_or(|project| project.id != input.request.project_id)
    {
        return Err(internal("Import view inputs do not name the destination."));
    }
    let features = crate::preset::features(&setup.preset)
        .ok_or_else(|| internal("Import view inputs have an unknown preset."))?;
    let settings = config.resolve_for_project(
        project
            .map(|project| project.root.as_str())
            .or(route.workdir.as_deref()),
        Some(&input.request.project_id),
        &format!("{}/{}", setup.model.provider, setup.model.model),
        setup.context_window.saturating_sub(setup.output_reserve),
    );
    let summaries = db
        .compartments(&dest.harness, &dest.session)
        .map_err(internal)?;
    let mut session = Session::new(route, setup, features, Some(db));
    let cut = input.positions.cut();
    let (tail, queued_drops_applied) =
        tail_edits(&input, cut.map_or(0, |(entry, _)| entry), digests)?;
    let view = session
        .first_import_view(&settings, cut, summaries, tail)
        .map_err(internal)?;
    Ok(FirstView {
        view,
        durable: session.durable(),
        queued_drops_applied,
    })
}

enum PartEdit {
    Drop,
    Replace(u64),
}

fn tail_edits(
    input: &ViewInputs<'_>,
    cut: u64,
    digests: &PartDigests,
) -> Result<(Vec<EditOp>, u64), Refusal> {
    let rows = input.positions.rows;
    let mut edits = BTreeMap::new();
    let mut queued_drops_applied = 0;
    for tag in &input.tags.resolved {
        let row = &rows[tag.row];
        let Some(entry) = row.entry.filter(|&entry| entry > cut) else {
            continue;
        };
        let part = &row.parts[tag.part].part;
        let queued = input.queued.contains(&tag.id);
        let op = match (queued, tag.drop, tag.number) {
            (false, None, _) => continue,
            (false, Some(LegacyDrop::Placeholder), Some(number)) => PartEdit::Replace(number),
            _ => PartEdit::Drop,
        };
        edits.insert((entry, part.as_str()), (row.mid.as_str(), op));
        queued_drops_applied += u64::from(queued);
    }
    for row in rows {
        let Some(entry) = row.entry.filter(|&entry| entry > cut) else {
            continue;
        };
        for part in &row.parts {
            if matches!(part.kind.as_str(), "reasoning" | "thinking") && part.signed {
                // A new history head or earlier tail edit changes the prefix
                // the runner's stored signature was issued for.
                edits.insert(
                    (entry, part.part.as_str()),
                    (row.mid.as_str(), PartEdit::Drop),
                );
            }
        }
    }
    let ops = edits
        .into_iter()
        .map(|((_, part), (mid, op))| {
            Ok(match op {
                PartEdit::Drop => EditOp::Drop {
                    mid: mid.into(),
                    part: Some(part.into()),
                },
                PartEdit::Replace(number) => {
                    let expect = digests
                        .get(mid)
                        .and_then(|parts| parts.get(part))
                        .filter(|digest| digest.with_str(|value| !value.is_empty()))
                        .ok_or_else(|| {
                            internal(format!(
                                "Missing destination digest for message {mid}, part {part}."
                            ))
                        })?;
                    EditOp::Replace {
                        mid: mid.into(),
                        part: part.into(),
                        field: "output".into(),
                        value: json!(crate::lanes::placeholder(number)),
                        expect: expect.clone(),
                    }
                }
            })
        })
        .collect::<Result<_, Refusal>>()?;
    Ok((ops, queued_drops_applied))
}
