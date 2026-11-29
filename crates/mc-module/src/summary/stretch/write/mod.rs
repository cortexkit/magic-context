//! Produce and validate a stretch text without publishing a history view.

pub(crate) mod child;
pub(crate) mod queue;
pub(crate) mod reply;
pub(crate) mod schedule;
pub(crate) mod store;

#[cfg(test)]
mod child_tests;
#[cfg(test)]
mod queue_tests;
#[cfg(test)]
mod reply_tests;
#[cfg(test)]
mod store_tests;
