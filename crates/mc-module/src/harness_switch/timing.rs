//! Timings for one service operation, not for other users of the mover.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub(crate) enum Part {
    Plan,
    Save,
    Pause,
    Checkpoint,
    Lock,
    FirstView,
}

#[derive(Clone, Default)]
pub(super) struct Report(Arc<Mutex<Totals>>);

#[derive(Default)]
struct Totals {
    plan: Duration,
    save: Duration,
    write: Duration,
    pause: Duration,
    checkpoint: Duration,
    lock: Duration,
    first_view: Duration,
    tables: BTreeMap<String, Duration>,
}

thread_local! {
    static ACTIVE: RefCell<Option<Report>> = const { RefCell::new(None) };
}

pub(super) struct Binding(Option<Report>);

impl Drop for Binding {
    fn drop(&mut self) {
        ACTIVE.with(|active| active.replace(self.0.take()));
    }
}

impl Report {
    pub(super) fn bind(&self) -> Binding {
        Binding(ACTIVE.with(|active| active.replace(Some(self.clone()))))
    }

    pub(super) fn add(&self, part: Part, elapsed: Duration) {
        let mut totals = self.0.lock().unwrap_or_else(|err| err.into_inner());
        *match part {
            Part::Plan => &mut totals.plan,
            Part::Save => &mut totals.save,
            Part::Pause => &mut totals.pause,
            Part::Checkpoint => &mut totals.checkpoint,
            Part::Lock => &mut totals.lock,
            Part::FirstView => &mut totals.first_view,
        } += elapsed;
    }

    pub(super) fn check(&self, switch_id: &str, elapsed: Duration, ok: bool, obstacles: usize) {
        let t = self.0.lock().unwrap_or_else(|err| err.into_inner());
        tracing::info!(switch_id = %switch_id, ok, obstacles, elapsed_ms = ms(elapsed), plan_read_ms = ms(t.plan),
            plan_save_ms = ms(t.save), write_ms = ms(t.write), slowest_tables_ms = ?t.slowest_tables(),
            pause_ms = ms(t.pause), checkpoint_ms = ms(t.checkpoint), lock_wait_ms = ms(t.lock),
            first_view_ms = ms(t.first_view), "ck-mc: harness switch: move.check timings");
    }

    pub(super) fn run(&self, switch_id: &str, elapsed: Duration, ok: bool, source_advanced: bool) {
        let t = self.0.lock().unwrap_or_else(|err| err.into_inner());
        tracing::info!(switch_id = %switch_id, ok, source_advanced, elapsed_ms = ms(elapsed), plan_read_ms = ms(t.plan),
            plan_save_ms = ms(t.save), write_ms = ms(t.write), slowest_tables_ms = ?t.slowest_tables(),
            pause_ms = ms(t.pause), checkpoint_ms = ms(t.checkpoint), lock_wait_ms = ms(t.lock),
            first_view_ms = ms(t.first_view), "ck-mc: harness switch: move.run timings");
    }
}

impl Totals {
    fn slowest_tables(&self) -> Vec<(&str, u64)> {
        let mut tables: Vec<_> = self.tables.iter().collect();
        tables.sort_by_key(|(_, elapsed)| std::cmp::Reverse(**elapsed));
        tables
            .into_iter()
            .take(3)
            .map(|(table, elapsed)| (table.as_str(), ms(*elapsed)))
            .collect()
    }
}

fn ms(elapsed: Duration) -> u64 {
    elapsed.as_millis() as u64
}

pub(crate) struct Stamp(Option<(Report, Part, Instant)>);

impl Drop for Stamp {
    fn drop(&mut self) {
        if let Some((report, part, start)) = self.0.take() {
            report.add(part, start.elapsed());
        }
    }
}

pub(crate) fn start(part: Part) -> Stamp {
    Stamp(
        ACTIVE
            .with_borrow(|active| active.clone())
            .map(|report| (report, part, Instant::now())),
    )
}

pub(crate) fn wrote(phase: &str, elapsed: Duration) {
    let Some(report) = ACTIVE.with_borrow(|active| active.clone()) else {
        return;
    };
    if phase.starts_with("stage/") {
        report.add(Part::Save, elapsed);
        return;
    }
    let mut totals = report.0.lock().unwrap_or_else(|err| err.into_inner());
    totals.write += elapsed;
    // These are table names from the plan, never the bound chat keys or text.
    let mut parts = phase.split('/');
    if matches!(parts.next(), Some("rekey" | "renumber")) {
        if let Some(table) = parts.next().filter(|name| {
            !matches!(
                *name,
                "trigger_metadata" | "compartment_scores" | "message_index_skip"
            )
        }) {
            *totals.tables.entry(table.to_owned()).or_default() += elapsed;
        }
    }
}
