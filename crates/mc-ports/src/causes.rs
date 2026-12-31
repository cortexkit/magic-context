//! The facts ck-mc sends beside app read refusals.

use cortexkit_causes::{
    Cause, CauseList, Causes, StaticCauseDefinition as Definition, StaticCauseList,
    StaticValueSpec, Value,
};
use cortexkit_role_compaction::wire::Refusal;

/// The app read that serves recorded diagnostic findings.
pub const DIAGNOSTICS_FINDINGS_OP: &str = "diagnostics.findings";

/// A cause with the code and values chosen by one of the constructors below.
pub struct Entry(Cause);

fn entry(definition: Definition) -> Entry {
    Entry(Cause::new(definition.code, definition.group))
}

macro_rules! without_values {
    ($($code:ident, $group:literal, $about:literal;)*) => {
        const LIST: StaticCauseList = StaticCauseList::new(crate::MODULE_ID, &[
            $(Definition::new(stringify!($code), $group, $about),)*
            PROJECT_WITHOUT_CHATS,
            RESTORED_STORE_UNREADABLE,
            RESTORED_KEPT_NOT_WRITTEN,
            RESTORED_FONSO_NOT_MADE_HERE,
        ]);

        $(pub fn $code() -> Entry {
            entry(Definition::new(stringify!($code), $group, $about))
        })*
    };
}

without_values! {
    answer_too_large, "limit", "An answer or its first row exceeds what the app can receive. There is nothing to retry with the same request.";
    chat_being_deleted, "not_found", "The chat is being deleted from this computer and is no longer served here.";
    chat_not_started, "wait", "The chat has not prepared its transcript for reading. Let the chat run once after startup.";
    chat_not_unique, "defect", "The read found conflicting records for the same chat id and cannot safely pick one. There is nothing the person needs to do.";
    chat_ready_with_next_message, "wait", "The chat is known but the app's read-only copy is not ready. Send a message in that chat to make it available.";
    chat_unknown, "not_found", "The module does not know the requested chat. Choose another chat.";
    chats_unreadable, "disk", "Stored information for the chat could not be read. Try opening the same view again later.";
    function_unknown, "update", "The requested function is not part of this version of the module. Check for an update.";
    head_changed_meanwhile, "wait", "The app requested part of a previously confirmed context view after a replacement was offered. The app reloads the context.";
    memories_unreadable, "disk", "The requested memories or their information could not be read. Try opening the same view again later.";
    memory_gone, "not_found", "The requested memory is no longer available to the app. Return to the memory list.";
    messages_lost, "disk", "Some older messages of the chat can't be searched, because the stored part that holds them can't be opened. The search still answers with everything else. There is nothing the person needs to do.";
    search_unreadable, "disk", "The chat's message search could not read its data. Try searching again later.";
    summary_approval_changed, "wait", "The earlier spending check of a chat's summary no longer fits its account or price. After a short pause a new summary is started, with a new check.";
    summary_gone, "not_found", "The requested summary could not be found among this chat's summaries. Return to the chat.";
    summary_totals_missing, "connection", "A chat's summary waits because what the person's other computers spent isn't added up yet. It goes on by itself.";
    summary_without_model, "other", "No AI model may write a chat's summary, or none can. The next entry, if there is one, is the reason that AI Model Routing gave.";
}

const PROJECT_WITHOUT_CHATS: Definition = Definition::new(
    "project_without_chats", "not_found",
    "The module has not set up a chat for this project. If needed, run a chat in this project once.",
).with_values(&[StaticValueSpec::thing("project", "project").optional()]);

pub const STORE_UNREADABLE: &str = "store_unreadable";
pub const KEPT_NOT_WRITTEN: &str = "kept_not_written";
pub const FONSO_NOT_MADE_HERE: &str = "fonso_not_made_here";

const RESTORED_STORE_UNREADABLE: Definition = Definition::new(
    STORE_UNREADABLE,
    "disk",
    "The restored stores could not be opened or taken over. The restore did not start using them.",
);

const RESTORED_KEPT_NOT_WRITTEN: Definition = Definition::new(
    KEPT_NOT_WRITTEN,
    "disk",
    "The backup couldn’t be restored without losing work you made on this computer. Your previous data is kept.",
);

const RESTORED_FONSO_NOT_MADE_HERE: Definition = Definition::new(
    FONSO_NOT_MADE_HERE,
    "disk",
    "A Fonso on this computer came from the computer of the backup, so that backup can’t be brought back here.",
);

/// What a code of this module's own in a refused restore means. `ck` has its
/// own words for the codes of the restore contract, so those give none.
pub fn of_restore(code: &str) -> Option<Causes> {
    [
        RESTORED_STORE_UNREADABLE,
        RESTORED_KEPT_NOT_WRITTEN,
        RESTORED_FONSO_NOT_MADE_HERE,
    ]
    .into_iter()
    .find(|definition| definition.code == code)
    .map(|definition| Causes::from(entry(definition).0))
}

pub fn project_without_chats(project: Option<&str>) -> Entry {
    let Entry(mut cause) = entry(PROJECT_WITHOUT_CHATS);
    // A caller can supply any text here. Only a project id belongs in the
    // value: the app can supply its own name for that id.
    if let Some(id) = project.filter(|id| {
        id.strip_prefix("pj-").is_some_and(|hex| {
            hex.len() == 16
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    }) {
        cause = cause.with_value("project", Value::thing(id));
    }
    Entry(cause)
}

/// The `causes` of a row that waits or is paused: our own entry, then those of
/// the part that refused, as [`passed_on`] keeps them.
pub fn of_row(Entry(own): Entry, origin: &[serde_json::Value]) -> serde_json::Value {
    let own = std::iter::once(own.to_json_value());
    own.chain(origin.iter().cloned()).collect()
}

/// The causes in `detail` as they may be stored and passed on: each complete,
/// with the id of the module that gave it, and all of them within what an
/// answer can hold.
pub fn passed_on(detail: &serde_json::Value, module: &str) -> Vec<serde_json::Value> {
    const MAX_ENTRIES: usize = 7;
    const MAX_BYTES: usize = 4 * 1024;
    let mut room = MAX_BYTES;
    Causes::from_detail(detail)
        .map(Causes::into_vec)
        .unwrap_or_default()
        .into_iter()
        .map(|cause| match cause.module {
            None => cause.with_module(module),
            Some(_) => cause,
        })
        .filter(|cause| cause.check().is_ok())
        .take(MAX_ENTRIES)
        .map(|cause| cause.to_json_value())
        .take_while(|entry| match room.checked_sub(entry.to_string().len()) {
            Some(left) => {
                room = left;
                true
            }
            None => false,
        })
        .collect()
}

pub fn published_list() -> CauseList {
    LIST.to_list()
}

pub fn attach(mut refusal: Refusal, Entry(cause): Entry) -> Refusal {
    // Do not discard an older wire detail, even if it has no slot for causes.
    if refusal
        .detail
        .as_ref()
        .is_none_or(serde_json::Value::is_object)
    {
        let causes = Causes::new(vec![cause]).expect("one cause always fits the list");
        refusal.detail = Some(causes.add_to_detail(refusal.detail.take()));
    }
    refusal
}

#[cfg(test)]
#[path = "causes/ledger_tests.rs"]
mod tests;
