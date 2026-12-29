//! Keeper protection is separate from the policy used by verify and curate.

macro_rules! person_edit {
    () => {
        "EXISTS(SELECT 1 FROM memory_history h JOIN memory_journal j ON j.decision_key = h.decision_key
               WHERE h.memory_id = m.id AND j.operation LIKE 'person\\_%' ESCAPE '\\'
                  AND j.operation NOT IN ('person_undo', 'person_undo_run'))"
    };
}

/// Whether history records a person's edit, as SQL over `memories m`.
pub const PERSON_EDIT: &str = person_edit!();

/// Whether the keeper must leave a memory alone, as SQL over `memories m`.
/// Undoing an automated write is not itself a person edit. An earlier person
/// edit or an original person source still protects the memory.
pub const PROTECTED: &str = concat!(
    "(COALESCE(m.safety_critical, 0) = 1 OR m.status = 'permanent'
    OR m.authority = 'policy' OR m.source_type = 'person' OR ",
    person_edit!(),
    ")"
);

#[cfg(any(test, feature = "test-support"))]
#[path = "keeper_protect_tests.rs"]
pub mod tests;
