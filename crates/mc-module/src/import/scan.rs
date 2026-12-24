//! Fresh listings and local history facts for `import.scan`.

use std::cmp::{Ordering, Reverse};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{Connection, ErrorCode, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::harness_map::stored_harnesses;
use super::old_store::{self, OldStoreRead};
use super::wire::{
    HarnessListings, History, Imported, ListingPosition, ListingStatus, Listings, ScanChat,
    ScanCursor, ScanParams, ScanReason, ScanReply, StoreState, Subagent,
};
use crate::context_db::ContextDb;

/// A feed on one of the two management surfaces. Thalamus lists OpenCode 2
/// and Pi separately, and one of them can fail while the other answers.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Feed {
    Opencode2,
    Pi,
    OhMyPi,
}

impl Feed {
    pub fn request_harness(self) -> &'static str {
        match self {
            Self::Opencode2 => "opencode2",
            Self::Pi => "pi",
            Self::OhMyPi => "omp",
        }
    }

    fn scan_harness(self) -> &'static str {
        match self {
            Self::OhMyPi => "oh-my-pi",
            other => other.request_harness(),
        }
    }
}

/// Fetch an `import.list_sources` page on the feed's management route.
/// Implementations supply the bare reply result and bound the RPC wait.
#[async_trait::async_trait]
pub trait ListingPages: Sync {
    async fn page(&self, feed: Feed, after: Option<&str>, limit: u16) -> Result<Value, Refusal>;
}

// Members a runner adds later are passed over: refusing them would hide every
// chat of its listing.
#[derive(Deserialize)]
struct ThalamusPage {
    source: ThalamusSource,
    sessions: Vec<ListedChat>,
    #[serde(deserialize_with = "Option::deserialize")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct ThalamusSource {
    state: ThalamusState,
    location: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ThalamusState {
    Ok,
    None,
    Unreadable,
}

#[derive(Deserialize)]
struct ModelRunnerPage {
    chats: Vec<Value>,
    next_after: Option<String>,
}

#[derive(Deserialize)]
struct ListedChat {
    // The pinned providers imply the harness by the requested feed. Keep an
    // explicit harness if supplied so an unmapped one can be shown as such.
    harness: Option<String>,
    session: String,
    title: Option<String>,
    folder: String,
    created_at_ms: i64,
    updated_at_ms: i64,
    message_count: u64,
    subagent: ListedSubagent,
    supported: bool,
    unsupported: Option<Unsupported>,
    writer_version: Option<String>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ListedSubagent {
    No,
    Maybe,
    Yes,
}

#[derive(Deserialize)]
struct Unsupported {
    code: String,
}

struct Listed {
    harness: String,
    chat: ListedChat,
}

impl Listed {
    fn key(&self) -> (Reverse<i64>, &str, &str) {
        (
            Reverse(self.chat.updated_at_ms),
            &self.harness,
            &self.chat.session,
        )
    }
}

/// Every chat the runners list now, with all pages read.
pub(super) struct Feeds {
    opencode: Option<Vec<Listed>>,
    pi: Option<Vec<Listed>>,
    runner: Option<Vec<Listed>>,
    opencode_store: Option<OpencodeStore>,
    opencode_file: Option<PathBuf>,
}

/// The status of each listing, and of the two surfaces they come from.
fn statuses(opencode: bool, pi: bool, runner: bool) -> Listings {
    let status = |answered| {
        if answered {
            ListingStatus::Ok
        } else {
            ListingStatus::Unavailable
        }
    };
    Listings {
        thalamus: status(opencode && pi),
        model_runner: status(runner),
        harnesses: Some(HarnessListings {
            opencode2: status(opencode),
            pi: status(pi),
            oh_my_pi: status(runner),
        }),
    }
}

/// What a listing says about where a chat ran and when.
pub(super) struct ChatFolder<'a> {
    pub harness: &'a str,
    pub session: &'a str,
    pub folder: &'a str,
    pub updated_ms: i64,
}

impl Feeds {
    pub(super) async fn fetch(pages: &dyn ListingPages) -> Self {
        let mut opencode_store = None;
        let mut opencode_file = None;
        let (mut opencode, pi, runner) = tokio::join!(
            fetch(
                pages,
                Feed::Opencode2,
                Some((&mut opencode_store, &mut opencode_file))
            ),
            fetch(pages, Feed::Pi, None),
            fetch(pages, Feed::OhMyPi, None),
        );
        // OpenCode 1 keeps its database at the path where OpenCode 2 would
        // have its own. Such a file has no OpenCode 2 chats, whichever way
        // the listing says that it found none.
        if let Some(file) = opencode_file
            .clone()
            .filter(|_| !matches!(opencode_store, Some(OpencodeStore::At(_))))
        {
            let probed = file.clone();
            if tokio::task::spawn_blocking(move || never_opened_by_opencode2(&probed))
                .await
                .unwrap_or(false)
            {
                opencode = Some(Vec::new());
                opencode_store = Some(OpencodeStore::At(file));
            }
        }
        Self {
            opencode,
            pi,
            runner,
            opencode_store,
            opencode_file,
        }
    }

    /// Which listings answered, without the status of each program: only the
    /// scan's reply has that.
    pub(super) fn status(&self) -> Listings {
        Listings {
            harnesses: None,
            ..statuses(
                self.opencode.is_some(),
                self.pi.is_some(),
                self.runner.is_some(),
            )
        }
    }

    /// The listed chats, subagents included.
    pub(super) fn chats(&self) -> impl Iterator<Item = ChatFolder<'_>> {
        [&self.opencode, &self.pi, &self.runner]
            .into_iter()
            .flatten()
            .flatten()
            .map(|listed| ChatFolder {
                harness: &listed.harness,
                session: &listed.chat.session,
                folder: &listed.chat.folder,
                updated_ms: listed.chat.updated_at_ms,
            })
    }

    /// Where OpenCode's own database is, if the listing named a place this
    /// computer can open.
    pub(super) fn opencode_file(&self) -> Option<&Path> {
        self.opencode_file.as_deref()
    }
}

async fn fetch(
    pages: &dyn ListingPages,
    feed: Feed,
    mut opencode: Option<(&mut Option<OpencodeStore>, &mut Option<PathBuf>)>,
) -> Option<Vec<Listed>> {
    let mut result = Vec::new();
    let mut continuations = HashSet::new();
    let mut after = None;
    loop {
        let body = pages.page(feed, after.as_deref(), 500).await.ok()?;
        let (chats, next) = if feed == Feed::OhMyPi {
            let page: ModelRunnerPage = serde_json::from_value(body).ok()?;
            let chats = page
                .chats
                .into_iter()
                .filter_map(model_runner_chat)
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            (chats, page.next_after)
        } else {
            let page: ThalamusPage = serde_json::from_value(body).ok()?;
            let unreadable = matches!(page.source.state, ThalamusState::Unreadable);
            if let (Feed::Opencode2, Some((store, file))) = (feed, opencode.take()) {
                *file = page
                    .source
                    .location
                    .is_absolute()
                    .then(|| page.source.location.clone());
                if !unreadable {
                    *store = Some(opencode_store_of(page.source));
                }
            }
            if unreadable {
                return None;
            }
            (page.sessions, page.next)
        };
        for mut chat in chats {
            if !chat.supported && chat.unsupported.is_none() {
                return None;
            }
            let harness = chat
                .harness
                .take()
                .unwrap_or_else(|| feed.scan_harness().into());
            result.push(Listed { harness, chat });
        }
        let Some(next) = next else {
            return Some(result);
        };
        if next.is_empty() || !continuations.insert(next.clone()) {
            return None;
        }
        after = Some(next);
    }
}

fn model_runner_chat(mut row: Value) -> Option<Result<ListedChat, serde_json::Error>> {
    if row.get("supported").and_then(Value::as_bool) == Some(false)
        && row.get("unsupported").is_some_and(Value::is_object)
    {
        // A broken journal may have no chat identity at all. It cannot be
        // offered as a chat, but it does not make the entire feed unavailable.
        row.get("session")?;
        row.as_object_mut()?
            .entry("message_count")
            .or_insert(0.into());
    }
    Some(serde_json::from_value(row))
}

/// A converted OpenCode chat still needs the old message table's order.
/// Only Thalamus's OpenCode feed may identify that database.
pub(crate) async fn opencode_db(pages: &dyn ListingPages) -> Option<PathBuf> {
    let response = pages.page(Feed::Opencode2, None, 1).await.ok()?;
    let ThalamusPage { source, .. } = serde_json::from_value(response).ok()?;
    opencode_location(source)
}

fn opencode_location(source: ThalamusSource) -> Option<PathBuf> {
    match opencode_store_of(source) {
        OpencodeStore::At(path) => Some(path),
        OpencodeStore::Absent | OpencodeStore::Unusable => None,
    }
}

/// What the OpenCode 2 listing says about OpenCode's own database. Only an
/// explicit `none` proves there is no store; an `ok` whose location this
/// computer can't use (not an absolute path here) proves nothing.
enum OpencodeStore {
    Absent,
    At(PathBuf),
    Unusable,
}

fn opencode_store_of(source: ThalamusSource) -> OpencodeStore {
    match source.state {
        ThalamusState::None => OpencodeStore::Absent,
        ThalamusState::Ok if source.location.is_absolute() => OpencodeStore::At(source.location),
        ThalamusState::Ok | ThalamusState::Unreadable => OpencodeStore::Unusable,
    }
}

// Model Runner pages in file-path order, not activity order. Fetch all pages
// afresh, then continue in scan order rather than relaying a provider token.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Keyset {
    last: (Reverse<i64>, String, String),
}

enum Position {
    Start,
    After(Keyset),
    Exhausted,
}

/// Thalamus's position in a scan cursor holds one for each of its listings,
/// because they page independently when one of them fails for a while.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ThalamusPosition {
    opencode2: ListingPosition,
    pi: ListingPosition,
}

/// A place in each listing: OpenCode 2, Pi and Oh My Pi.
type Positions = [Position; 3];

fn decode_positions(cursor: Option<ScanCursor>) -> Result<Positions, Refusal> {
    let Some(cursor) = cursor else {
        return Ok([Position::Start, Position::Start, Position::Start]);
    };
    let [opencode, pi] = match cursor.thalamus {
        ListingPosition::Start {} => [Position::Start, Position::Start],
        ListingPosition::Exhausted {} => [Position::Exhausted, Position::Exhausted],
        ListingPosition::After { cursor } => {
            let both: ThalamusPosition =
                serde_json::from_str(&cursor).map_err(|_| malformed_position())?;
            [
                Position::decode(both.opencode2)?,
                Position::decode(both.pi)?,
            ]
        }
    };
    Ok([opencode, pi, Position::decode(cursor.model_runner)?])
}

fn encode_positions([opencode, pi, runner]: Positions) -> ScanCursor {
    let thalamus = match (opencode.encode(), pi.encode()) {
        (ListingPosition::Start {}, ListingPosition::Start {}) => ListingPosition::Start {},
        (ListingPosition::Exhausted {}, ListingPosition::Exhausted {}) => {
            ListingPosition::Exhausted {}
        }
        (opencode2, pi) => ListingPosition::After {
            cursor: serde_json::to_string(&ThalamusPosition { opencode2, pi })
                .expect("scan position serializes"),
        },
    };
    ScanCursor {
        thalamus,
        model_runner: runner.encode(),
    }
}

fn malformed_position() -> Refusal {
    Refusal::invalid_params("cursor", "malformed import scan position")
}

impl Position {
    fn decode(position: ListingPosition) -> Result<Self, Refusal> {
        match position {
            ListingPosition::Start {} => Ok(Self::Start),
            ListingPosition::Exhausted {} => Ok(Self::Exhausted),
            ListingPosition::After { cursor } => serde_json::from_str::<Keyset>(&cursor)
                .map(Self::After)
                .map_err(|_| malformed_position()),
        }
    }

    fn encode(self) -> ListingPosition {
        match self {
            Self::Start => ListingPosition::Start {},
            Self::Exhausted => ListingPosition::Exhausted {},
            Self::After(keyset) => ListingPosition::After {
                cursor: serde_json::to_string(&keyset).expect("scan position serializes"),
            },
        }
    }

    fn includes(&self, listed: &Listed) -> bool {
        match self {
            Self::Start => true,
            Self::Exhausted => false,
            Self::After(Keyset { last }) => listed.key() > (last.0, &last.1, &last.2),
        }
    }

    fn advance(&mut self, listed: &Listed) {
        let (updated, harness, session) = listed.key();
        *self = Self::After(Keyset {
            last: (updated, harness.to_owned(), session.to_owned()),
        });
    }
}

/// The three listings, in the order of [`Positions`].
type Providers = [Option<Vec<Listed>>; 3];

/// Merge freshly fetched listings with the two stores. A continuation is
/// not a snapshot: an unreturned chat whose timestamp moves to the newer
/// side of its provider's key can be missed until the next scan from Start.
/// If a provider moves a returned chat to the older side by lowering its
/// timestamp, the chat can appear again on a later page.
pub async fn scan(
    params: ScanParams,
    pages: &dyn ListingPages,
    old_store_path: &Path,
    module: Arc<ContextDb>,
) -> Result<ScanReply, Refusal> {
    let limit = usize::from(params.effective_limit());
    let positions = decode_positions(params.cursor)?;
    let Feeds {
        opencode,
        pi,
        runner,
        opencode_store,
        ..
    } = Feeds::fetch(pages).await;
    let old_store_path = old_store_path.to_owned();
    tokio::task::spawn_blocking(move || {
        merge(
            [opencode, pi, runner],
            positions,
            limit,
            &old_store_path,
            opencode_store.as_ref(),
            &module,
        )
    })
    .await
    .map_err(internal)?
}

fn merge(
    providers: Providers,
    mut positions: Positions,
    limit: usize,
    old_store_path: &Path,
    opencode_store: Option<&OpencodeStore>,
    module: &ContextDb,
) -> Result<ScanReply, Refusal> {
    let opencode = if providers[0].is_some() {
        match opencode_store {
            Some(OpencodeStore::At(path)) => {
                // Use the WAL and fingerprint checks without scanning unrelated message pages.
                old_store::read_database(path, 2, read_opencode_sessions, |_| false).ok()
            }
            Some(OpencodeStore::Absent) => Some(OpencodeSessions::default()),
            Some(OpencodeStore::Unusable) | None => None,
        }
    } else {
        None
    };
    // Selection still falls back to an empty snapshot. The count is numeric
    // only when the listing completed and either said there is no OpenCode
    // store or named one that read cleanly.
    let opencode_count_proven = opencode.is_some();
    let opencode = opencode.unwrap_or_default();
    let old = old_store::read_listing(old_store_path, module, |conn| {
        let subagents = proven_subagents(conn)?;
        let page = select(&providers, &positions, limit, &subagents, &opencode);
        let history = page
            .rows
            .iter()
            .map(|(_, row)| read_history(conn, row))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let opencode1_chats = if opencode_count_proven {
            Some(opencode1_count(conn, &providers, &subagents, &opencode)?)
        } else {
            None
        };
        Ok((page, history, opencode1_chats))
    })
    .map_err(|old_store::Busy| busy())?;
    let mut store = old.status();
    let (page, history, opencode1_chats) = match old {
        OldStoreRead::Plugin {
            value: Ok(result), ..
        } => result,
        OldStoreRead::Plugin {
            value: Err(error), ..
        } if is_busy(&error) => return Err(busy()),
        other => {
            // With no 0.49 store there is no OpenCode 1 chat to convert,
            // whatever the OpenCode 2 side answered.
            let opencode1_chats = matches!(&other, OldStoreRead::None).then_some(0);
            if let OldStoreRead::Plugin {
                value: Err(error), ..
            } = other
            {
                log_unreadable(&error);
                store.state = StoreState::Unreadable;
            }
            let page = select(&providers, &positions, limit, &HashSet::new(), &opencode);
            let history = vec![None; page.rows.len()];
            (page, history, opencode1_chats)
        }
    };

    let chats = module
        .with_connection(|conn| {
            let tx = conn.transaction()?;
            let closed = crate::retire::rows::closed_sql("destination_session");
            let mut records = tx.prepare(&format!(
                "SELECT state, agent_id, session_ref, completed_at_ms, {closed}
             FROM mc_import_records
             WHERE source_harness = ?1 AND source_session = ?2"
            ))?;
            page.rows
                .iter()
                .zip(history)
                .map(|((_, row), facts)| scan_chat(&mut records, row, facts, &opencode))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| {
            if is_busy(&error) {
                busy()
            } else {
                internal(error)
            }
        })?;

    for (provider, row) in page.rows {
        positions[provider].advance(row);
    }
    for (position, remaining) in positions.iter_mut().zip(page.remaining) {
        if remaining == Some(0) {
            *position = Position::Exhausted;
        }
    }
    let [opencode, pi, runner] = providers.each_ref().map(Option::is_some);
    let next = (!page.remaining.iter().all(|count| *count == Some(0)))
        .then(|| encode_positions(positions));
    Ok(ScanReply {
        store,
        listings: statuses(opencode, pi, runner),
        opencode1_chats,
        chats,
        next,
    })
}

struct Page<'a> {
    rows: Vec<(usize, &'a Listed)>,
    // None means the provider didn't answer, not that it has no more chats.
    remaining: [Option<usize>; 3],
}

fn select<'a>(
    providers: &'a Providers,
    positions: &Positions,
    limit: usize,
    subagents: &HashSet<String>,
    opencode: &OpencodeSessions,
) -> Page<'a> {
    let mut rows = Vec::new();
    for (provider, listing) in providers.iter().enumerate() {
        for row in listing.iter().flatten() {
            let session = &row.chat.session;
            let opencode_hidden = row.harness == "opencode2"
                && (opencode.children.contains(session) || background_holder(session));
            if row.chat.subagent != ListedSubagent::Yes
                && !subagents.contains(session)
                && !opencode_hidden
                && positions[provider].includes(row)
            {
                rows.push((provider, row));
            }
        }
    }
    rows.sort_unstable_by(|(_, a), (_, b)| a.key().cmp(&b.key()));
    let mut identities = HashSet::new();
    rows.retain(|(_, row)| identities.insert((&row.harness, &row.chat.session)));
    let mut remaining = providers
        .each_ref()
        .map(|listing| listing.as_ref().map(|_| 0));
    for (provider, _) in rows.drain(limit.min(rows.len())..) {
        *remaining[provider]
            .as_mut()
            .expect("listed provider is available") += 1;
    }
    Page { rows, remaining }
}

fn proven_subagents(conn: &Connection) -> rusqlite::Result<HashSet<String>> {
    let mut statement =
        conn.prepare("SELECT session_id FROM session_meta WHERE is_subagent != 0")?;
    let rows = statement.query_map([], |row| row.get(0))?;
    rows.collect()
}

#[derive(Default)]
struct OpencodeSessions {
    converted: HashSet<String>,
    children: HashSet<String>,
    continued_on_v1: HashSet<String>,
}

fn read_opencode_sessions(conn: &Connection) -> rusqlite::Result<OpencodeSessions> {
    let mut sessions = OpencodeSessions::default();
    if !has_table(conn, "session_v2")? {
        // Nothing is converted yet. A child session is a subagent's.
        sessions.children = conn
            .prepare("SELECT id FROM session WHERE parent_id != ''")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        return Ok(sessions);
    }
    let mut v2 = conn.prepare("SELECT id, coalesce(parent_id != '', 0) FROM session_v2")?;
    let mut rows = v2.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if row.get::<_, bool>(1)? {
            sessions.children.insert(id.clone());
        }
        sessions.converted.insert(id);
    }

    if has_table(conn, "session")? {
        read_opencode1_sessions(conn, &mut sessions)?;
    }
    Ok(sessions)
}

fn has_table(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
}

/// Whether the database holds OpenCode 1's chats and nothing of OpenCode 2.
/// One that can't be read says nothing.
fn never_opened_by_opencode2(path: &Path) -> bool {
    old_store::read_database(
        path,
        2,
        |conn| Ok(has_table(conn, "session")? && !has_table(conn, "session_v2")?),
        |_| false,
    )
    .unwrap_or(false)
}

fn read_opencode1_sessions(
    conn: &Connection,
    sessions: &mut OpencodeSessions,
) -> rusqlite::Result<()> {
    let mut statement = conn.prepare(
        "SELECT v1.id, v1.time_updated, v2.time_updated, coalesce(v1.parent_id != '', 0)
         FROM session v1 LEFT JOIN session_v2 v2 ON v2.id = v1.id",
    )?;
    // Break timestamp ties only when the latest message can be found from
    // the end of each session's index, without reading its message rows.
    let mut tails = if has_message_tail_index(conn, "message")?
        && has_message_tail_index(conn, "session_message")?
    {
        Some((
            conn.prepare("SELECT time_created FROM message WHERE session_id = ?1 ORDER BY time_created DESC LIMIT 1")?,
            conn.prepare("SELECT time_created FROM session_message WHERE session_id = ?1 ORDER BY time_created DESC LIMIT 1")?,
        ))
    } else {
        None
    };
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let Some(v2_updated) = row.get::<_, Option<i64>>(2)? else {
            if row.get::<_, bool>(3)? {
                sessions.children.insert(id);
            }
            continue;
        };
        let v1_updated: i64 = row.get(1)?;
        // The converter runs once. A later v1 tail is not in the v2 copy.
        // If the user continued the chat on both versions and v2 is newer,
        // times alone cannot tell which v1 turns were converted.
        let continued = match (v1_updated.cmp(&v2_updated), &mut tails) {
            (Ordering::Greater, _) => true,
            (Ordering::Equal, Some((v1, v2))) => {
                latest_message_time(v1, &id)? > latest_message_time(v2, &id)?
            }
            _ => false,
        };
        if continued {
            sessions.converted.remove(&id);
            sessions.continued_on_v1.insert(id);
        }
    }
    Ok(())
}

fn has_message_tail_index(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (
           SELECT 1 FROM pragma_index_list(?1) idx
           JOIN pragma_index_info(idx.name) first ON first.seqno = 0 AND first.name = 'session_id'
           JOIN pragma_index_info(idx.name) second ON second.seqno = 1 AND second.name = 'time_created'
           WHERE idx.partial = 0
         )",
        [table],
        |row| row.get(0),
    )
}

fn latest_message_time(
    statement: &mut rusqlite::Statement<'_>,
    session: &str,
) -> rusqlite::Result<Option<i64>> {
    statement.query_row([session], |row| row.get(0)).optional()
}

fn background_holder(session: &str) -> bool {
    // packages/plugin/src/v2/hidden-run-holder.ts mints this ID from the
    // directory hash, with optional collision slots. Titles can be edited.
    session.strip_prefix("ses_mc_bg_").is_some_and(|tail| {
        let hash = tail
            .strip_suffix("_2")
            .or_else(|| tail.strip_suffix("_3"))
            .unwrap_or(tail);
        hash.len() == 32 && hash.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    })
}

const HIGHEST_TAG: &str = "SELECT coalesce(max(tag_number), 0) FROM tags WHERE session_id = ?1";

fn read_history(conn: &Connection, listed: &Listed) -> rusqlite::Result<Option<History>> {
    let Some(mapped) = stored_harnesses(&listed.harness) else {
        return Ok(None);
    };
    let session = &listed.chat.session;
    let mut summaries = 0;
    let mut compartments = conn.prepare_cached(
        "SELECT harness, count(*) FROM compartments WHERE session_id = ?1 GROUP BY harness",
    )?;
    let mut rows = compartments.query([session])?;
    while let Some(row) = rows.next()? {
        if mapped.contains(&row.get::<_, String>(0)?.as_str()) {
            summaries += row.get::<_, i64>(1)? as u64;
        }
    }
    // From the end of the index: a long chat has hundreds of thousands of tags.
    let highest_tag: i64 = conn
        .prepare_cached(HIGHEST_TAG)?
        .query_row([session], |row| row.get(0))?;
    let mut held = summaries != 0;
    if !held && highest_tag != 0 {
        let mut tagged = conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM tags WHERE session_id = ?1 AND harness = ?2)",
        )?;
        for harness in mapped {
            held |= tagged.query_row([session.as_str(), harness], |row| row.get::<_, bool>(0))?;
        }
    }
    Ok(held.then_some(History {
        summaries,
        highest_tag: highest_tag as u64,
    }))
}

// Only session-owned rows with a harness can establish which host held the
// chat. Use columns present in schema 95 so the oldest store needs no upgrade.
const SHORT_TABLES: [&str; 14] = [
    "pending_ops",
    "session_meta",
    "session_projects",
    "compression_depth",
    "session_facts",
    "recomp_compartments",
    "recomp_facts",
    "primer_candidates",
    "compartment_events",
    "subagent_invocations",
    "historian_runs",
    "transform_decisions",
    "pending_session_cleanup",
    "message_history_index",
];

/// The tables with a chat's text or a row for each of its messages, and the
/// column that orders a chat's rows in an index. They hold gigabytes in an old
/// store, so the scan only seeks in them. A chat goes from one host to another
/// once, so its first and last row name every host it had.
const LONG_TABLES: [(&str, &str); 5] = [
    ("source_contents", "tag_id"),
    ("tags", "tag_number"),
    ("compartments", "sequence"),
    ("compartment_chunk_embeddings", "rowid"),
    ("message_history_source", "message_ordinal"),
];

/// The harness of a chat's first and of its last row.
fn end_hosts(table: &str, order: &str) -> String {
    let end = |direction: &str| {
        format!(
            "(SELECT harness FROM {table} WHERE session_id = ?1 ORDER BY {order} {direction} LIMIT 1)"
        )
    };
    format!("SELECT {}, {}", end("ASC"), end("DESC"))
}

fn next_session(table: &str) -> String {
    format!("SELECT min(session_id) FROM {table} WHERE session_id > ?1")
}

fn opencode1_count(
    conn: &Connection,
    providers: &Providers,
    subagents: &HashSet<String>,
    opencode: &OpencodeSessions,
) -> rusqlite::Result<u64> {
    let named: HashSet<&str> = providers
        .iter()
        .flatten()
        .flatten()
        .map(|row| row.chat.session.as_str())
        .collect();
    let candidate = |session: &str| {
        !named.contains(session)
            && !subagents.contains(session)
            && !opencode.converted.contains(session)
            && !opencode.continued_on_v1.contains(session)
            && !opencode.children.contains(session)
            && !background_holder(session)
    };

    // Whether every row seen so far names OpenCode 1.
    let mut sessions: HashMap<String, bool> = HashMap::new();
    let mut short = SHORT_TABLES
        .map(|table| format!("SELECT session_id, harness FROM {table}"))
        .join(" UNION ");
    short.push_str(" UNION SELECT session_id, harness FROM notes WHERE type = 'session'");
    let mut statement = conn.prepare(&short)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let Some(session) = row.get::<_, Option<String>>(0)? else {
            continue;
        };
        if candidate(&session) {
            *sessions.entry(session).or_insert(true) &= row.get_ref(1)?.as_str()? == "opencode";
        }
    }
    for (table, order) in LONG_TABLES {
        let mut ends = conn.prepare(&end_hosts(table, order))?;
        let mut next = conn.prepare(&next_session(table))?;
        let mut last = String::new();
        while let Some(session) = next.query_row([&last], |row| row.get::<_, Option<String>>(0))? {
            if candidate(&session) && sessions.get(&session) != Some(&false) {
                let only = ends.query_row([&session], |row| {
                    Ok(row.get_ref(0)?.as_str()? == "opencode"
                        && row.get_ref(1)?.as_str()? == "opencode")
                })?;
                sessions.insert(session.clone(), only);
            }
            last = session;
        }
    }
    Ok(sessions.values().filter(|only| **only).count() as u64)
}

fn scan_chat(
    records: &mut rusqlite::Statement<'_>,
    listed: &Listed,
    history: Option<History>,
    opencode: &OpencodeSessions,
) -> rusqlite::Result<ScanChat> {
    let chat = &listed.chat;
    let mut reason = None;
    let mut code = None;
    let mut imported = None;
    if stored_harnesses(&listed.harness).is_none() {
        reason = Some(ScanReason::Unsupported);
        code = Some("harness_unknown".into());
    } else {
        let record = records
            .query_row([&listed.harness, &chat.session], |row| {
                let state: String = row.get(0)?;
                if state == "retired" || row.get::<_, bool>(4)? {
                    Ok((Some(ScanReason::Retired), None))
                } else if state == "done" {
                    Ok((
                        Some(ScanReason::Imported),
                        Some(Imported {
                            agent_id: row.get(1)?,
                            session_ref: row.get(2)?,
                            at_ms: row.get(3)?,
                        }),
                    ))
                } else {
                    Ok((None, None))
                }
            })
            .optional()?;
        if let Some(record) = record {
            (reason, imported) = record;
        }
        if reason.is_none() {
            if listed.harness == "opencode2" && opencode.continued_on_v1.contains(&chat.session) {
                reason = Some(ScanReason::Unsupported);
                code = Some("opencode1_after_conversion".into());
            } else if !chat.supported {
                reason = Some(ScanReason::Unsupported);
                code = chat
                    .unsupported
                    .as_ref()
                    .map(|unsupported| unsupported.code.clone());
            }
        }
    }
    Ok(ScanChat {
        harness: listed.harness.clone(),
        session: chat.session.clone(),
        title: chat.title.clone().unwrap_or_default(),
        folder: chat.folder.clone(),
        created_ms: chat.created_at_ms,
        updated_ms: chat.updated_at_ms,
        messages: chat.message_count,
        subagent: if chat.subagent == ListedSubagent::Maybe {
            Subagent::Maybe
        } else {
            Subagent::No
        },
        history,
        importable: reason.is_none(),
        reason,
        code,
        imported,
        writer_version: chat.writer_version.clone(),
    })
}

pub(super) fn log_unreadable(error: &rusqlite::Error) {
    tracing::warn!(%error, "could not read import history");
}

pub(super) fn busy() -> Refusal {
    Refusal::new(
        "busy",
        "The import store is busy.",
        Some(json!({
            "retry_after_ms": super::service::RETRY_AFTER_MS
        })),
    )
}

pub(super) fn is_busy(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
}

pub(super) fn internal(error: impl std::fmt::Display) -> Refusal {
    tracing::error!(%error, "could not read import status");
    Refusal::new("internal", "Could not read import status.", None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An old store holds gigabytes in these tables. Reading one of them, or
    /// all rows of a long chat, made the import page wait for half a minute.
    #[test]
    fn long_tables_are_only_sought_in() {
        for schema in [
            include_str!("../../testdata/context-schema-95.sql"),
            include_str!("../../testdata/context-schema.sql"),
        ] {
            let conn = Connection::open_in_memory().unwrap();
            // Some of the file's own rows need a clock the tables don't have.
            let _ = conn.execute_batch(schema);
            let mut questions = vec![HIGHEST_TAG.to_owned()];
            for (table, order) in LONG_TABLES {
                questions.extend([end_hosts(table, order), next_session(table)]);
            }
            for question in questions {
                let plan: Vec<String> = conn
                    .prepare(&format!("EXPLAIN QUERY PLAN {question}"))
                    .unwrap()
                    .query_map([""], |row| row.get(3))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                assert!(plan.iter().any(|step| step.starts_with("SEARCH")));
                for step in plan {
                    assert!(
                        !step.contains("TEMP B-TREE")
                            && (!step.starts_with("SCAN") || step == "SCAN CONSTANT ROW"),
                        "{question}: {step}"
                    );
                }
            }
        }
    }
}
