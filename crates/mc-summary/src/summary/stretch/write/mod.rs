//! Produce and validate a stretch text without publishing a history view.

pub mod child;
pub(super) mod local;
pub mod queue;
pub mod reply;
pub mod schedule;
pub mod store;

#[cfg(test)]
mod child_tests;
#[cfg(test)]
mod queue_tests;
#[cfg(test)]
mod reply_tests;
#[cfg(test)]
mod store_tests;
