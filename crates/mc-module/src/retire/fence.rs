//! Write gates for code paths the store's fence triggers cannot cover.
//!
//! While a retire deletes a chat, a trigger on every table it deletes from
//! drops a row written for that chat (see `context_migrations_114`). Two
//! kinds of write need a check of their own, made inside the writer's
//! transaction: the full-text message index, a virtual table that cannot
//! carry a trigger, and the nightly tasks' results, which a model derived
//! from chats' rows read before a retire and which are keyed to the task,
//! not to the chat.

#[cfg(test)]
pub(crate) use crate::context_migrations::retire_114::retire_seen;
#[allow(unused_imports)]
pub(crate) use mc_db::closed_chats::{
    chat_closed_since, chat_closed_while_fenced, mark_run, message_text_fenced,
};

/// At module start, before anything writes: drop the retire's fence
/// when no delete is unfinished, or make it complete when one is
/// ([`crate::context_migrations::retire_114::settle`]). Only the
/// serving process calls this, once, before it serves.
pub fn settle_retire_fence(
    db: &crate::context_db::ContextDb,
) -> rusqlite::Result<crate::context_db::RetireFence> {
    db.with_connection(crate::context_migrations::retire_114::settle)
}
