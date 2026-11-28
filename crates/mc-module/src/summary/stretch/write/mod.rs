//! Produce and validate a stretch text without publishing a history view.

// The scheduler will call the child run; the offline lab will use the parser.
#[allow(dead_code)]
pub(crate) mod child;
#[allow(dead_code)]
pub(crate) mod reply;

#[cfg(test)]
mod child_tests;
#[cfg(test)]
mod reply_tests;
