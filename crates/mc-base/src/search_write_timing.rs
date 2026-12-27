//! Opt-in timings for synchronous message index writes on the calling thread.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct Sample {
    pub phase: &'static str,
    pub rows: usize,
    pub text_bytes: usize,
    pub held: Duration,
    pub cpu: Option<Duration>,
}

#[derive(Default)]
struct Recording {
    samples: Vec<Sample>,
    replay_rows: usize,
    replay_bytes: usize,
}

thread_local! {
    static RECORDING: RefCell<Option<Recording>> = const { RefCell::new(None) };
}

pub struct Recorder(PhantomData<Rc<()>>);

/// Observe committed transactions on this thread until the recorder is dropped.
pub fn record() -> Recorder {
    RECORDING.with_borrow_mut(|out| {
        assert!(out.is_none(), "search writes are already being recorded");
        *out = Some(Recording::default());
    });
    Recorder(PhantomData)
}

impl Recorder {
    pub fn take(&self) -> Vec<Sample> {
        RECORDING.with_borrow_mut(|out| std::mem::take(&mut out.as_mut().unwrap().samples))
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        RECORDING.with_borrow_mut(|out| *out = None);
    }
}

#[cfg(unix)]
fn thread_cpu() -> Option<Duration> {
    let cpu = nix::time::clock_gettime(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID).ok()?;
    Some(Duration::new(
        cpu.tv_sec().try_into().ok()?,
        cpu.tv_nsec().try_into().ok()?,
    ))
}

#[cfg(not(unix))]
fn thread_cpu() -> Option<Duration> {
    None
}

pub(crate) struct Clock {
    started: Instant,
    cpu: Option<Duration>,
}

pub(crate) struct Elapsed {
    held: Duration,
    cpu: Option<Duration>,
}

impl Clock {
    pub(crate) fn start() -> Option<Self> {
        RECORDING.with_borrow_mut(|out| {
            let out = out.as_mut()?;
            out.replay_rows = 0;
            out.replay_bytes = 0;
            Some(Self {
                started: Instant::now(),
                cpu: thread_cpu(),
            })
        })
    }

    pub(crate) fn stop(self) -> Elapsed {
        Elapsed {
            held: self.started.elapsed(),
            cpu: self
                .cpu
                .zip(thread_cpu())
                .map(|(before, after)| after.saturating_sub(before)),
        }
    }
}

impl Elapsed {
    pub(crate) fn save(self, phase: &'static str, rows: usize, text_bytes: usize) {
        let Self { held, cpu } = self;
        RECORDING.with_borrow_mut(|out| {
            out.as_mut().unwrap().samples.push(Sample {
                phase,
                rows,
                text_bytes,
                held,
                cpu,
            });
        });
    }

    pub(crate) fn save_replay(self, phase: &'static str) {
        let (rows, bytes) = RECORDING.with_borrow(|out| {
            let out = out.as_ref().unwrap();
            (out.replay_rows, out.replay_bytes)
        });
        self.save(phase, rows, bytes);
    }
}

pub(crate) fn replay_write(rows: usize, bytes: usize) {
    RECORDING.with_borrow_mut(|out| {
        if let Some(out) = out {
            out.replay_rows += rows;
            out.replay_bytes += bytes;
        }
    });
}
