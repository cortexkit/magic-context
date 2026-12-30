//! Reading messages from the runner in full, page by page.

use cortexkit_role_compaction::read::{
    Detail, Entry, ReadName, ReadPage, ReadRequest, Select, SessionRef,
};

use crate::client::{ClientError, RunnerClient};

#[path = "reads/retry.rs"]
mod retry;
pub use retry::{ReadWait, ReadWaitHandle};
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

/// A transcript reader, optionally using the session worker's read wait.
pub trait EntryReader: Sync {
    fn read_entries(
        &self,
        session: &SessionRef,
        request: ReadRequest,
    ) -> impl std::future::Future<Output = Result<ReadPage, ClientError>> + Send;

    /// Whether the last read's failure already has a log line: the one that
    /// announced the wait which refused it or which it started.
    fn failure_logged(&self) -> bool {
        false
    }
}

impl<C: RunnerClient> EntryReader for C {
    fn read_entries(
        &self,
        session: &SessionRef,
        request: ReadRequest,
    ) -> impl std::future::Future<Output = Result<ReadPage, ClientError>> + Send {
        self.read(session, request)
    }
}

/// Effective read ceilings and the diagnostic window budget, fixed at Setup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    pub page_entries: Option<u64>,
    pub page_bytes: Option<u64>,
    pub select_max: Option<u64>,
    pub window_entries: Option<u64>,
    pub window_bytes: Option<u64>,
}

impl Limits {
    pub fn from_setup(limits: Option<&cortexkit_role_compaction::setup::Limits>) -> Self {
        let mut effective = Self::default();
        if let Some(limits) = limits {
            if let Some(page) = &limits.page {
                effective.page_entries = page.max_entries;
                effective.page_bytes = page.max_bytes;
            }
            effective.select_max = limits.select_max;
            if let Some(window) = &limits.window {
                effective.window_entries = window.entries;
                effective.window_bytes = window.bytes;
            }
        }
        effective
    }

    pub fn after(&self, after: Option<u64>, limit: Option<u64>, detail: Detail) -> ReadRequest {
        ReadRequest::new(
            Select::After {
                after_ordinal: after,
                limit: match (limit, self.page_entries) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                },
            },
            detail,
        )
        .with_max_bytes(self.page_bytes.unwrap_or(1 << 20).min(1 << 20))
    }

    /// The runner states its own ceiling; 256 only bounds requests when it
    /// states none, not when it explicitly permits a larger selection.
    pub fn named_limit(&self) -> usize {
        usize::try_from(self.select_max.unwrap_or(256)).unwrap_or(usize::MAX)
    }
}

/// A continuing empty page cannot advance a transcript read.
pub fn check_page(
    session: &SessionRef,
    after: Option<u64>,
    page: &ReadPage,
) -> Result<(), ClientError> {
    if page.entries.is_empty() && page.next_after.is_some() {
        tracing::warn!(
            target: "mc_module::reads",
            session = %session.session,
            ?after,
            next_after = ?page.next_after,
            "ck-mc: session: runner fault: an empty read page carries a next_after marker"
        );
        return Err(ClientError::new("runner fault: empty continuing read page"));
    }
    Ok(())
}

/// The message of a named read whose runner answered twice without saying
/// what became of a name.
pub const UNANSWERED: &str = "runner fault: named read left names unanswered after their retry";

/// Read any number of names in full, sequentially, retaining reply order.
/// A failed request fails the whole read rather than returning partial entries.
pub async fn named<C: EntryReader, N: Clone>(
    client: &C,
    session: &SessionRef,
    names: Vec<N>,
    limits: Limits,
    select: impl Fn(Vec<N>) -> Select,
) -> Result<Vec<Entry>, ClientError> {
    named_detail(client, session, names, limits, Detail::Full, select).await
}

pub async fn named_detail<C: EntryReader, N: Clone>(
    client: &C,
    session: &SessionRef,
    names: Vec<N>,
    limits: Limits,
    detail: Detail,
    select: impl Fn(Vec<N>) -> Select,
) -> Result<Vec<Entry>, ClientError> {
    Ok(
        named_detail_pages(client, session, names, limits, detail, select)
            .await?
            .into_iter()
            .flat_map(|page| page.entries)
            .collect(),
    )
}

/// A named read for callers that also need the family of each page's counts.
pub async fn named_detail_pages<C: EntryReader, N: Clone>(
    client: &C,
    session: &SessionRef,
    names: Vec<N>,
    limits: Limits,
    detail: Detail,
    select: impl Fn(Vec<N>) -> Select,
) -> Result<Vec<ReadPage>, ClientError> {
    let mut pages = Vec::new();
    let select_max = limits.named_limit();
    if select_max == 0 && !names.is_empty() {
        return Err(ClientError::new("runner permits no named reads"));
    }
    for chunk in names.chunks(select_max.max(1)) {
        let mut selection = select(chunk.to_vec());
        // Give every unanswered name one retry, but never let a runner keep
        // a session's read alive by repeatedly leaving names unanswered.
        for retry in [false, true] {
            let mut page = client
                .read_entries(session, ReadRequest::new(selection.clone(), detail))
                .await?;
            let unanswered = page.unanswered.take().unwrap_or_default();
            pages.push(page);
            if unanswered.is_empty() {
                break;
            }
            if retry {
                tracing::warn!(
                    target: "mc_module::reads",
                    session = %session.session,
                    "ck-mc: session: runner fault: named read left names unanswered after their retry"
                );
                return Err(ClientError::new(UNANSWERED));
            }
            let next = match &selection {
                Select::Mids { .. } => Select::Mids {
                    mids: unanswered
                        .iter()
                        .filter_map(|name| match name {
                            ReadName::Mid(mid) => Some(mid.clone()),
                            _ => None,
                        })
                        .collect(),
                },
                Select::Tags { .. } => Select::Tags {
                    tags: unanswered
                        .iter()
                        .filter_map(|name| match name {
                            ReadName::Tag(tag) => Some(*tag),
                            _ => None,
                        })
                        .collect(),
                },
                _ => return Err(ClientError::new("named read requires mids or tags")),
            };
            selection = next;
        }
    }
    Ok(pages)
}

/// What a range read is for, named in the log when it fails.
#[derive(Clone, Copy, Debug)]
pub enum Purpose {
    Expand,
    SummaryChunk,
    PublicationCheck,
}

impl Purpose {
    fn name(self) -> &'static str {
        match self {
            Self::Expand => "expand",
            Self::SummaryChunk => "summary_chunk",
            Self::PublicationCheck => "publication_check",
        }
    }
}

/// How the log names a failed read's refusal: whether the same read can be
/// answered later.
fn failure_class(error: &ClientError) -> &'static str {
    use cortexkit_role_compaction::wire::codes;
    use cortexkit_role_llm_runner::errors;

    let Some(code) = error.code.as_deref() else {
        return "no_answer";
    };
    if errors::is_retryable(code) {
        "transient"
    } else if errors::is_wait(code) {
        "wait"
    } else if errors::CODES.contains(&code)
        || matches!(
            code,
            "invalid_request"
                | codes::UNKNOWN_METHOD
                | codes::ROUTE_UNBOUND
                | codes::COMPACTION_NOT_PERMITTED
                | codes::NUMBERS_UNKNOWN
        )
    {
        "permanent"
    } else {
        "unknown"
    }
}

/// The messages with ordinals from `from` up to, not including, `until`,
/// oldest first. `stop` ends the read early once it returns true for the
/// messages read so far, so a caller with a budget never reads further than
/// it can use. A failure is logged here, because some callers drop the error;
/// the line leaves out the error's own text, which can quote the runner.
pub async fn full_range<C: EntryReader>(
    client: &C,
    session: &SessionRef,
    from: u64,
    until: u64,
    limits: Limits,
    purpose: Purpose,
    mut stop: impl FnMut(&[Entry]) -> bool,
) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    let mut after = from.checked_sub(1);
    while after.is_none_or(|ordinal| ordinal + 1 < until) {
        let request = limits.after(after, None, Detail::Full);
        let page = client
            .read_entries(session, request)
            .await
            .map_err(|error| {
                if !client.failure_logged() {
                    tracing::warn!(
                        target: "mc_module::reads",
                        session = %session.session,
                        purpose = purpose.name(),
                        from,
                        until,
                        code = error.code.as_deref().unwrap_or("none"),
                        class = failure_class(&error),
                        "ck-mc: session: a transcript read failed"
                    );
                }
                format!("session.read: {error:?}")
            })?;
        check_page(session, after, &page).map_err(|error| format!("session.read: {error:?}"))?;
        let next = page.next_after;
        for entry in page.entries {
            if entry.ordinal >= until {
                return Ok(entries);
            }
            entries.push(entry);
        }
        if next.is_none() || stop(&entries) {
            break;
        }
        after = next;
    }
    Ok(entries)
}

/// The messages holding these tag numbers, in full.
pub async fn by_tags<C: EntryReader>(
    client: &C,
    session: &SessionRef,
    tags: Vec<u64>,
    limits: Limits,
) -> Result<Vec<Entry>, String> {
    by_tags_placed(client, session, tags, limits)
        .await
        .map_err(|error| match error {
            TagsRead::NumbersUnknown(tags) => numbers_unknown_error(&tags, false),
            TagsRead::Failed(error) => error,
        })
}

/// Why a read by tag numbers returned no entries.
#[derive(Debug, PartialEq, Eq)]
pub enum TagsRead {
    /// The runner can't place these numbers (compaction contract W1.3,
    /// `numbers_unknown`): they belong to history it serves without part
    /// numbers. Permanent for the session, so the caller must never ask for
    /// them again.
    NumbersUnknown(Vec<u64>),
    /// Any other failure, as text for the tool's answer.
    Failed(String),
}

/// [`by_tags`], telling numbers the runner refused as unknown apart from
/// other failures. The runner refuses the whole read when any requested
/// number is unknown and names the ones it covers; a refusal that names
/// none is taken to cover every number its own request asked for, since
/// nothing narrows it.
pub async fn by_tags_placed<C: EntryReader>(
    client: &C,
    session: &SessionRef,
    tags: Vec<u64>,
    limits: Limits,
) -> Result<Vec<Entry>, TagsRead> {
    // One request per chunk, as `named` would split them, so a refusal that
    // names no numbers marks only what its own request asked for.
    let size = usize::try_from(limits.select_max.unwrap_or(256))
        .unwrap_or(usize::MAX)
        .max(1);
    let mut entries = Vec::new();
    for chunk in tags.chunks(size) {
        let asked = chunk.to_vec();
        let read = named(client, session, asked.clone(), limits, |tags| {
            Select::Tags { tags }
        })
        .await
        .map_err(|error| {
            if error.code.as_deref()
                != Some(cortexkit_role_compaction::wire::codes::NUMBERS_UNKNOWN)
            {
                return TagsRead::Failed(format!("session.read: {error:?}"));
            }
            let named: Option<Vec<u64>> = error
                .detail
                .as_ref()
                .and_then(|detail| detail.get("tags"))
                .and_then(|tags| serde_json::from_value(tags.clone()).ok())
                .filter(|tags: &Vec<u64>| !tags.is_empty());
            TagsRead::NumbersUnknown(named.unwrap_or(asked))
        })?;
        entries.extend(read);
    }
    Ok(entries)
}

/// The tool error for tag numbers the runner can't place. The model saw
/// those numbers on older history that the runner can no longer number, so
/// it is told why, and how to read that history by message instead. It is
/// told the summaries cover that history only when `summarized` says they
/// reach it. When `names_expand` is false, the error names no tool: a
/// `session` chat's plan may not carry `ctx_expand`, so naming it would
/// point at a tool the model may not have.
pub fn numbers_unknown_error(tags: &[u64], summarized: bool) -> String {
    numbers_unknown_error_for(tags, summarized, true)
}

pub fn numbers_unknown_error_for(tags: &[u64], summarized: bool, names_expand: bool) -> String {
    let named = tags
        .iter()
        .map(|tag| format!("§{tag}§"))
        .collect::<Vec<_>>()
        .join(", ");
    let read = if summarized && names_expand {
        "The session's summaries cover it; read it with ctx_expand message=<ordinal> or a start/end range, or find it with ctx_search."
    } else if summarized {
        "The session's summaries cover it; read it by message instead: message=<ordinal>, or a start/end range."
    } else if names_expand {
        "Read it by message instead: ctx_expand message=<ordinal>, or a start/end range."
    } else {
        "Read it by message instead: message=<ordinal>, or a start/end range."
    };
    format!(
        "Error: {named} can't be addressed by tag number: that part of the history no longer has tag numbers the runner can establish. {read}"
    )
}

#[cfg(test)]
#[path = "reads_tests.rs"]
pub(crate) mod tests;
