use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::File;
use std::path::Path;

use cortexkit_role_compaction::read::SessionRef;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::context_db::{ContextDb, StoredCompartment};
use crate::count::Counter;
use crate::storage_paths::{CONTEXT_DB, SESSION_DB};
use crate::store::Store;
use crate::summary::line;
use crate::summary::render::{
    history_local_budget, HistoryCounts, SummaryBody, UndatedHistoryCounts,
};

use super::super::print::{render_fold, FoldedHistory, Run};
use super::super::write::child::{Text, WriteOutcome};
use super::super::write::{reply, store};
use super::super::{cut_history_stretches, fingerprint, writer_input, HistoryStretch};
use super::files::{Directory, Paths};
use super::{dates, Args};

pub(super) fn run(args: &Args, paths: &Paths, out: &Directory) -> Result<Option<usize>, String> {
    let scratch = paths.copy_store()?;
    let db = ContextDb::open(&scratch.path().join(CONTEXT_DB))?;
    let counter = Counter::for_model(Some(&args.model));
    let now = crate::summary::run::now_ms();
    crate::summary::stretch::guard_history_stretch_fingerprints(&db, &args.harness, &args.session)?;
    cut_history_stretches(&db, &args.harness, &args.session, now)?;
    let mut stretches =
        crate::summary::stretch::history_stretches(&db, &args.harness, &args.session)?;
    let mut rows = db.compartments(&args.harness, &args.session)?;
    if args.export_inputs {
        export(out, &stretches, &rows)?;
    }

    let mut cleared = None;
    let mut reports = Vec::new();
    if let Some(file) = paths.open_texts()? {
        cleared = Some(stretches.iter().filter(|row| row.has_text()).count());
        clear_texts_for_replay(&db, args)?;
        reports = import(&db, args, &stretches, file, now)?;
        stretches = crate::summary::stretch::history_stretches(&db, &args.harness, &args.session)?;
    }
    write_json(
        out,
        "stretches.json",
        &stretches.iter().map(cut_report).collect::<Vec<_>>(),
    )?;
    write_json(out, "texts.json", &reports)?;

    let session_path = scratch.path().join(SESSION_DB);
    let sessions = match &args.runner {
        Some(_) if session_path.exists() => Some(Store::open(&session_path)?),
        _ => None,
    };
    let key = SessionRef::new(
        args.runner.as_deref().unwrap_or(""),
        &args.harness,
        &args.session,
    );
    dates::date(&mut rows, &db, &key, sessions.as_ref());
    render(out, args, counter, &rows, &stretches, cleared)?;
    Ok(cleared)
}

fn export(
    out: &Directory,
    stretches: &[HistoryStretch],
    rows: &[StoredCompartment],
) -> Result<(), String> {
    let dir = out.create_child(Path::new("inputs"))?;
    for stretch in stretches {
        let start = rows.partition_point(|row| row.sequence < stretch.first_sequence);
        let end = rows.partition_point(|row| row.sequence <= stretch.last_sequence);
        let input = writer_input(&rows[start..end]);
        if fingerprint(&input) != stretch.input_fingerprint {
            return Err(format!(
                "stretch {}: export does not match the cut's input fingerprint",
                stretch.stretch_index
            ));
        }
        dir.write(
            &format!("stretch-{:03}.md", stretch.stretch_index),
            input.as_bytes(),
        )?;
    }
    Ok(())
}

fn cut_report(row: &HistoryStretch) -> Value {
    json!({
        "stretch_index": row.stretch_index,
        "first_sequence": row.first_sequence, "last_sequence": row.last_sequence,
        "first_message": row.first_message, "last_message": row.last_message,
        "members": row.members, "input_tokens": row.input_tokens, "input_fingerprint": row.input_fingerprint,
        "created_at": row.created_at, "form_tokens": row.form_tokens, "model": row.model,
    })
}

fn clear_texts_for_replay(db: &ContextDb, args: &Args) -> Result<(), String> {
    // Only the lab clears texts, and only on its disposable copy: an input
    // file should not accidentally render any of the texts it came to replace.
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE history_stretches SET p1 = NULL, p2 = NULL, p3 = NULL, p4 = NULL,
         p1_tokens = NULL, p2_tokens = NULL, p3_tokens = NULL, p4_tokens = NULL,
         model = NULL, written_at = NULL, attempts = 0, next_attempt_at = NULL
         WHERE session_id = ?1 AND harness = ?2",
            rusqlite::params![args.session, args.harness],
        )
    })
    .map(|_| ())
    .map_err(|error| format!("clearing copied stretch texts: {error}"))
}

#[derive(Deserialize)]
struct Entry {
    stretch_index: i64,
    input_fingerprint: String,
    reply: String,
}

fn import(
    db: &ContextDb,
    args: &Args,
    stretches: &[HistoryStretch],
    file: File,
    now: i64,
) -> Result<Vec<Value>, String> {
    let entries: Vec<Value> = serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|error| format!("cannot read --texts as a JSON list: {error}"))?;
    let mut stored = HashSet::new();
    entries.into_iter().enumerate().map(|(i, value)| {
        let index = value["stretch_index"].as_i64();
        let refuse = |reason: &str| json!({"entry": i + 1, "stretch_index": index, "status": "refused", "reason": reason});
        if index.is_some_and(|index| stored.contains(&index)) {
            return Ok(refuse("duplicate entry: a valid text was already stored for this stretch"));
        }
        if !value.is_object() {
            return Ok(refuse("expected an object with stretch_index, input_fingerprint and reply"));
        }
        let entry: Entry = match serde_json::from_value(value) {
            Ok(entry) => entry,
            Err(error) => return Ok(refuse(&format!("invalid entry: {error}"))),
        };
        let Ok(at) = stretches.binary_search_by_key(&entry.stretch_index, |row| row.stretch_index) else {
            return Ok(refuse("no closed stretch has this index"));
        };
        let stretch = &stretches[at];
        if entry.input_fingerprint != stretch.input_fingerprint {
            return Ok(refuse("input fingerprint does not match the closed stretch"));
        }
        let forms = match reply::parse(&entry.reply, stretch.first_message, stretch.last_message)
            .and_then(|parsed| parsed.finish(None)) {
            Ok(forms) => forms,
            Err(error) => return Ok(refuse(&error.to_string())),
        };
        let form_lengths = std::array::from_fn::<_, 4, _>(|i| forms[i].as_ref().map(|body| body.chars().count()));
        let form_tokens = std::array::from_fn(|i| forms[i].as_ref().map(|body| mc_tokenizer::estimate_tokens(body) as u64));
        // The file does not say which model wrote its texts. `--model` only
        // picks the tokenizer the render counts with, so it is not recorded
        // as the author of an imported text.
        let outcome = WriteOutcome::Written(Text { forms, form_tokens, model: "lab-import".into(), child: None });
        if !store::commit(db, &args.harness, &args.session, stretch, &outcome, now)
            .map_err(|error| format!("storing stretch {}: {error}", entry.stretch_index))? {
            return Err(format!("stretch {} changed while importing its text", entry.stretch_index));
        }
        stored.insert(entry.stretch_index);
        Ok(json!({"entry": i + 1, "stretch_index": index, "status": "stored", "form_lengths": form_lengths}))
    }).collect()
}

fn render(
    out: &Directory,
    args: &Args,
    counter: Counter,
    rows: &[StoredCompartment],
    stretches: &[HistoryStretch],
    cleared: Option<usize>,
) -> Result<(), String> {
    let counter_name = counter.family().map_or_else(
        || "built-in estimator".to_owned(),
        |family| format!("{family:?}"),
    );
    let mut table = format!(
        "# History replay\n\nResolved model: `{}` ({counter_name}, prose ratio {}).\n\n",
        args.model,
        counter.calibration().prose_ratio
    );
    if let Some(cleared) = cleared {
        writeln!(table, "Copied texts cleared: {cleared}\n").expect("String writes cannot fail");
    }
    table.push_str("| Budget | Local budget | Run | Printed run (stretch:level) | Text tokens | Without (P1/P2/P3/P4/title/hidden) | With (P1/P2/P3/P4/title/hidden) | No rest budget |\n\
                    | ---: | ---: | --- | --- | ---: | --- | --- | --- |\n");
    let counts = HistoryCounts::default();
    let undated_counts = UndatedHistoryCounts::default();
    for &budget in &args.budgets {
        let local = history_local_budget(budget as f64, Some(&args.model)) as u64;
        let plain = render_fold(rows, counter, &counts, Run::without_stretches(local as f64));
        let run = Run::new(
            stretches,
            rows,
            local as f64,
            counter,
            &undated_counts,
            false,
        );
        let due = listing(run.due.iter().map(|row| row.stretch_index.to_string()));
        let with = render_fold(rows, counter, &counts, run);
        let printed = listing(
            with.printed_stretches
                .iter()
                .map(|row| format!("{}:P{}", row.stretch_index, row.level)),
        );
        let without_forms = form_counts(rows, &plain, None);
        let covered = with
            .printed_stretches
            .last()
            .and_then(|last| {
                stretches
                    .iter()
                    .find(|row| row.stretch_index == last.stretch_index)
            })
            .map(|row| row.last_sequence);
        let with_forms = form_counts(rows, &with, covered);
        writeln!(
            table,
            "| {budget} | {} | {due} | {printed} | {} | {without_forms} | {with_forms} | {} |",
            line::effective_budget(local as f64),
            with.printed_tokens,
            if with.no_rest_budget { "yes" } else { "no" }
        )
        .expect("String writes cannot fail");
        out.write(
            &format!("budget-{budget}-without.txt"),
            plain.block.as_bytes(),
        )?;
        out.write(&format!("budget-{budget}-with.txt"), with.block.as_bytes())?;
    }
    out.write("table.md", table.as_bytes())
}

fn listing(items: impl Iterator<Item = String>) -> String {
    let items = items.collect::<Vec<_>>();
    if items.is_empty() {
        "—".into()
    } else {
        items.join(", ")
    }
}

fn form_counts(rows: &[StoredCompartment], folded: &FoldedHistory, covered: Option<i64>) -> String {
    let mut counts = [0usize; line::NOT_SHOWN as usize];
    for &(_, tier, _) in &folded.summary_items {
        counts[usize::from(tier - 1)] += 1;
    }
    let remaining = rows
        .iter()
        .filter(|row| {
            covered.is_none_or(|last| row.sequence > last)
                && !SummaryBody::from(*row).is_no_content(&row.title)
        })
        .count();
    counts[usize::from(line::NOT_SHOWN - 1)] = remaining - folded.summary_items.len();
    counts.map(|n| n.to_string()).join("/")
}

pub(super) fn write_json(
    out: &Directory,
    name: &str,
    value: &impl Serialize,
) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(|error| format!("{name}: {error}"))?;
    bytes.push(b'\n');
    out.write(name, &bytes)
}
