//! Entorhinal's list of the chats on this computer whose agent is retired
//! (`agent.retired_chats`), behind an interface the decision is written
//! against ([`RetiredChats`]).
//!
//! The decision needs to know whether it has the whole list. So a read is
//! either complete, every page read to its end in one pass, or unknown:
//! an error, no answer in time, a page that can't be read, a member this
//! build does not know, a cursor that does not move on, or more pages than
//! [`MAX_PAGES`]. An unknown read never stands for an empty list.

use std::future::Future;

use super::rows::Role;

/// One chat Entorhinal lists for a retired agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RetiredChat {
    /// The retired agent (`gone` with reason `deleted`) the chat counts
    /// for: the agent it was started under, or the agent that one was merged
    /// into, possibly through several merges, which was then retired.
    /// Entorhinal follows the merges; the module does not.
    pub retired_agent_id: String,
    /// The agent the chat was started under.
    pub agent_id: String,
    /// Whether the chat was opened on this computer. When it was, `harness`
    /// and `session` name it as the module keys it. When it was not (it was
    /// moved here and never opened), both are `None` and the chat is named
    /// by the ref of its move, `(ref_kind, reference)`.
    pub opened_here: bool,
    pub harness: Option<String>,
    pub session: Option<String>,
    pub ref_kind: String,
    pub reference: String,
    pub role: Option<Role>,
    /// Other agents that hold the same chat id, under another harness.
    pub also_held_by: Vec<HeldBy>,
}

/// Another agent holding a listed chat's id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeldBy {
    pub agent_id: String,
    pub harness: String,
}

/// One read of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Listing {
    /// Every page was read to its end in one pass. `caught_up` holds only
    /// when every page said Entorhinal has applied the fleet's log up to
    /// the head it last saw.
    Complete {
        chats: Vec<RetiredChat>,
        caught_up: bool,
    },
    /// Anything else, with why.
    Unknown(String),
}

/// The read the decision makes of Entorhinal.
pub(crate) trait RetiredChats: Send + Sync + 'static {
    fn read(&self) -> impl Future<Output = Listing> + Send;
}

/// One page of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Page {
    pub chats: Vec<RetiredChat>,
    pub next_cursor: Option<String>,
    pub caught_up: bool,
    /// Entorhinal's store incarnation. Read, and never compared: the
    /// decision rests on two complete reads, whatever happened between
    /// them.
    #[allow(dead_code)]
    pub incarnation: String,
}

/// How many pages one read follows at most: 1,000 pages, which at the 500
/// chats a page the module asks for ([`super::wire::PAGE_LIMIT`]) is
/// 500,000 chats. A list longer than that, or a cursor that never ends,
/// makes the read unknown instead of looping.
pub(crate) const MAX_PAGES: usize = 1_000;

/// How an unknown read caused by a member this build does not know is
/// worded: this, then the member's path ([`unknown_member_path`]).
pub(crate) const UNKNOWN_MEMBER: &str = "Entorhinal's list has a member this build does not know: ";

/// The member's path when `why` says a read was unknown because the list
/// has a member this build does not know.
pub(crate) fn unknown_member_path(why: &str) -> Option<&str> {
    why.strip_prefix(UNKNOWN_MEMBER)
}

/// Read the list to its end through `fetch` (the page after a cursor,
/// `None` for the first).
///
/// Each page is its own snapshot: a chat can appear or vanish between two
/// pages of one read. That is safe here because nothing is deleted on one
/// read: a delete needs two complete reads, a minute apart, that both list
/// the chat.
pub(crate) async fn read_pages<F, Fut>(mut fetch: F) -> Listing
where
    F: FnMut(Option<String>) -> Fut,
    Fut: Future<Output = Result<Page, String>>,
{
    let mut chats = Vec::new();
    let mut caught_up = true;
    let mut cursor: Option<String> = None;
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..MAX_PAGES {
        let page = match fetch(cursor.clone()).await {
            Ok(page) => page,
            Err(why) => return Listing::Unknown(why),
        };
        chats.extend(page.chats);
        caught_up &= page.caught_up;
        match page.next_cursor {
            None => return Listing::Complete { chats, caught_up },
            Some(next) => {
                if cursor.as_deref() == Some(next.as_str()) || !seen.insert(next.clone()) {
                    return Listing::Unknown("the list's cursor did not move on".into());
                }
                cursor = Some(next);
            }
        }
    }
    Listing::Unknown(format!("the list has more than {MAX_PAGES} pages"))
}
