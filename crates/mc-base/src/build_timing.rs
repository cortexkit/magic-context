//! Where a slow view build spent its time.
//!
//! A runner that is about to write its prompt to the provider's cache in full
//! anyway waits up to two seconds for a rebuilt view (a ride). When the build
//! takes longer, the request goes out with the old view and the new one
//! follows, so the whole prompt is written twice. A build that took [`SLOW`]
//! or longer therefore writes one line that says which stage took how long.
//!
//! A build and the save that follows it run on one thread without waiting for
//! anything else, so the stages report to a record that thread holds: code
//! anywhere below the build opens a [`stage`], and nothing has to be passed
//! down. A stage's time is its own, without the stages opened inside it, and
//! one that runs more than once adds up, so the stages and `rest` together
//! are the build's time. While no build is recorded, a stage does nothing.
//!
//! The line names stages and counts only, never any text of the chat.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_compaction::view::View;

use crate::tool_timing::{SLOW, WARN};

thread_local! {
    static RECORD: RefCell<Option<Record>> = const { RefCell::new(None) };
}

/// The build recorded on a thread: the running one, or one whose view still
/// has to be saved.
struct Record {
    session: SessionRef,
    began: Instant,
    stages: Vec<(&'static str, Duration)>,
    /// The stages running now, outermost first: when each began, and how
    /// much of its time the stages inside it took.
    open: Vec<(Instant, Duration)>,
    /// The version and edit count of the view built, and when it was done.
    built: Option<(u64, usize, Instant)>,
}

/// Record the build that `session` starts now on this thread. A record still
/// held there is of a view nobody saved, and goes.
pub fn begin(session: &SessionRef) {
    RECORD.set(Some(Record {
        session: session.clone(),
        began: Instant::now(),
        stages: Vec::new(),
        open: Vec::new(),
        built: None,
    }));
}

/// The build ended. One without a view is over, and logged when it was slow;
/// one with a view goes on until the view is saved ([`saved`]).
pub fn built(op: &'static str, view: Option<&View>) {
    let Some(view) = view else {
        if let Some(record) = RECORD.take() {
            record.log(op, Instant::now());
        }
        return;
    };
    RECORD.with_borrow_mut(|record| {
        if let Some(record) = record {
            record.built = Some((view.version, view.edits.len(), Instant::now()));
        }
    });
}

/// `session`'s view `version` was saved, or given up: the time since it was
/// built is the save's, and the build is logged when it was slow. Without a
/// version, any view built for `session`.
pub fn saved(op: &'static str, session: &SessionRef, version: Option<u64>) {
    let record = RECORD.with_borrow_mut(|record| {
        record.take_if(|record| {
            record.session == *session
                && record
                    .built
                    .is_some_and(|(built, _, _)| version.is_none_or(|version| version == built))
        })
    });
    if let Some(mut record) = record {
        let now = Instant::now();
        if let Some((_, _, built)) = record.built {
            record.add("save", now.saturating_duration_since(built));
        }
        record.log(op, now);
    }
}

/// One stage of a build, until it is dropped.
pub struct Stage {
    name: &'static str,
    /// When the build it belongs to began.
    of: Option<Instant>,
    _measured: crate::notice_cost_timing::Span,
}

/// Time the enclosing block as stage `name` of the build recorded on this
/// thread, and as a span of the opt-in notice measurement.
pub fn stage(name: &'static str) -> Stage {
    let of = RECORD.with_borrow_mut(|record| {
        let record = record.as_mut().filter(|record| record.built.is_none())?;
        record.open.push((Instant::now(), Duration::ZERO));
        Some(record.began)
    });
    Stage {
        name,
        of,
        _measured: crate::notice_cost_timing::span(name),
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let Some(of) = self.of else { return };
        RECORD.with_borrow_mut(|record| {
            let Some(record) = record.as_mut().filter(|record| record.began == of) else {
                return;
            };
            let Some((began, inside)) = record.open.pop() else {
                return;
            };
            let took = began.elapsed();
            if let Some((_, outer)) = record.open.last_mut() {
                *outer += took;
            }
            record.add(self.name, took.saturating_sub(inside));
        });
    }
}

impl Record {
    fn add(&mut self, name: &'static str, took: Duration) {
        match self.stages.iter_mut().find(|(known, _)| *known == name) {
            Some((_, total)) => *total += took,
            None => self.stages.push((name, took)),
        }
    }

    /// Each stage with its whole milliseconds, in the order they first
    /// ended, and `rest`, the time in none of them. A stage below one
    /// millisecond counts into `rest`.
    fn steps(&self, elapsed: Duration) -> String {
        let mut line = String::new();
        let mut named = Duration::ZERO;
        for (name, took) in &self.stages {
            if took.as_millis() > 0 {
                named += *took;
                let _ = write!(line, "{name}={} ", took.as_millis());
            }
        }
        let rest = elapsed.saturating_sub(named).as_millis();
        let _ = write!(line, "rest={rest}");
        line
    }

    /// Log the build when it took [`SLOW`] or longer until `ended`. `op` is
    /// what asked for it.
    fn log(&self, op: &'static str, ended: Instant) {
        let elapsed = ended.saturating_duration_since(self.began);
        if elapsed < SLOW {
            return;
        }
        let elapsed_ms = elapsed.as_millis();
        let steps = self.steps(elapsed);
        let edit_count = self.built.map(|(_, edits, _)| edits);
        let (steps, session, caller) = (
            steps.as_str(),
            self.session.session.as_str(),
            self.session.runner.as_str(),
        );
        if elapsed >= WARN {
            tracing::warn!(
                op,
                elapsed_ms,
                session,
                caller,
                edit_count,
                steps,
                "ck-mc slow view build"
            );
        } else {
            tracing::info!(
                op,
                elapsed_ms,
                session,
                caller,
                edit_count,
                steps,
                "ck-mc slow view build"
            );
        }
    }
}

/// Tests only: make the build recorded on this thread look as if it began
/// `earlier` sooner, so a slow one needs no waiting.
#[cfg(any(test, feature = "test-support"))]
pub fn begun_earlier(earlier: Duration) {
    RECORD.with_borrow_mut(|record| {
        record.as_mut().expect("a recorded build").began -= earlier;
    });
}

/// Tests only: every stage so far of the build whose view waits for its
/// save, those under a millisecond included, in microseconds.
#[cfg(any(test, feature = "test-support"))]
pub fn stages_of_the_built_view() -> String {
    RECORD.with_borrow(|record| {
        let record = record.as_ref().expect("a recorded build");
        let (_, _, built) = record.built.expect("a built view");
        let mut line: String = record
            .stages
            .iter()
            .map(|(name, took)| format!("{name}={} ", took.as_micros()))
            .collect();
        let named: Duration = record.stages.iter().map(|(_, took)| *took).sum();
        let whole = built.saturating_duration_since(record.began);
        let _ = write!(
            line,
            "rest={} save={}",
            whole.saturating_sub(named).as_micros(),
            built.elapsed().as_micros()
        );
        line
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(name: &str) -> SessionRef {
        SessionRef::new("runner", "host", name)
    }

    fn view(version: u64) -> View {
        View::seal(version, vec![])
    }

    fn stages() -> Vec<&'static str> {
        RECORD.with_borrow(|record| {
            record
                .iter()
                .flat_map(|record| &record.stages)
                .map(|(name, _)| *name)
                .collect()
        })
    }

    #[test]
    fn the_stages_and_the_rest_add_up_to_the_build() {
        begin(&session("s"));
        let mut record = RECORD.take().unwrap();
        for (name, ms) in [("head.fold", 200), ("view.check", 0), ("store", 120)] {
            record.add(name, Duration::from_millis(ms));
        }
        record.add("head.fold", Duration::from_millis(100));
        assert_eq!(
            record.steps(Duration::from_millis(500)),
            "head.fold=300 store=120 rest=80"
        );
    }

    #[test]
    fn only_a_build_of_half_a_second_is_logged() {
        begin(&session("s"));
        let record = RECORD.take().unwrap();
        let (_, log) = crate::test_log::logged(|| {
            record.log("ride", record.began + SLOW - Duration::from_millis(1));
            record.log("notice", record.began + SLOW);
        });
        assert_eq!(log.matches("ck-mc slow view build").count(), 1, "{log}");
        assert!(log.contains("notice") && !log.contains("ride"), "{log}");
    }

    #[test]
    fn a_stage_keeps_its_own_time_and_adds_up_over_its_runs() {
        begin(&session("s"));
        for _ in 0..2 {
            let _outer = stage("outer");
            let _inner = stage("inner");
        }
        assert_eq!(stages(), ["inner", "outer"]);
        let record = RECORD.take().unwrap();
        let named: Duration = record.stages.iter().map(|(_, took)| *took).sum();
        assert!(named <= record.began.elapsed());
        drop(stage("without a build"));
        assert!(stages().is_empty());
    }

    #[test]
    fn only_the_save_of_the_built_view_ends_its_record() {
        begin(&session("s"));
        built("ride", Some(&view(3)));
        drop(stage("after the build"));
        saved("notice", &session("other"), None);
        saved("notice", &session("s"), Some(4));
        assert!(stages().is_empty());
        assert!(RECORD.with_borrow(Option::is_some));
        saved("notice", &session("s"), Some(3));
        assert!(RECORD.with_borrow(Option::is_none));
    }

    #[test]
    fn a_build_without_a_view_ends_at_once_and_a_new_one_replaces_an_unsaved_one() {
        begin(&session("s"));
        built("ride", None);
        assert!(RECORD.with_borrow(Option::is_none));
        begin(&session("s"));
        let left_open = stage("left open");
        built("ride", Some(&view(1)));
        begin(&session("s"));
        drop(left_open);
        assert!(stages().is_empty());
    }
}
