//! The two-pass historian: the summarizer's first turn publishes summaries
//! and candidate facts, each anchored to the lines that state it, and a
//! second turn in the same child conversation reconciles the candidates with
//! the project's memories, applying only edits that pass deterministic gates
//! and narrow model checks. Ported from the plugin's
//! `memory/turn-one-publication.ts`, `turn-two*.ts` and `lifecycle-*.ts`.

pub mod applier;
pub(crate) mod closed_material;
pub mod constants;
pub mod envelope;
pub mod gates;
pub(crate) mod pack_authority;
pub(crate) mod stored_text;
pub(crate) mod stored_text_sql;
pub mod text;
pub mod turn_one;
pub mod turn_two;

pub(crate) use crate::context_db::first_turn::join_evidence_parts;

#[cfg(test)]
mod tests;
