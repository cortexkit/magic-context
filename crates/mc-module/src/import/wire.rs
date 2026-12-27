//! Request, result and error frame bodies for `mc-import/v1`.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_role_compaction::view::View;
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};

pub const DEFAULT_LIMIT: u16 = 200;
pub const MAX_LIMIT: u16 = 500;
const CURSOR_PREFIX: &str = "mci1.";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "method", content = "params", deny_unknown_fields)]
pub enum Request {
    #[serde(rename = "import.scan")]
    Scan(ScanParams),
    #[serde(rename = "import.projects")]
    Projects(ProjectsParams),
    #[serde(rename = "import.check")]
    Check(CheckParams),
    #[serde(rename = "import.project")]
    Project(ProjectParams),
    #[serde(rename = "import.run")]
    Run(RunParams),
}

impl Request {
    /// Decode the original frame, so duplicate members cannot disappear into
    /// a JSON value before the typed request sees them.
    pub fn decode(body: &[u8]) -> Result<Self, cortexkit_role_compaction::wire::Refusal> {
        serde_json::from_slice(body).map_err(|error| {
            cortexkit_role_compaction::wire::Refusal::invalid_params("params", error.to_string())
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScanParams {
    #[serde(
        default,
        deserialize_with = "scan_cursor",
        skip_serializing_if = "Option::is_none"
    )]
    pub cursor: Option<ScanCursor>,
    #[serde(
        default,
        deserialize_with = "scan_limit",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<u16>,
}

impl ScanParams {
    pub fn effective_limit(&self) -> u16 {
        self.limit.unwrap_or(DEFAULT_LIMIT)
    }
}

fn scan_cursor<'de, D: Deserializer<'de>>(d: D) -> Result<Option<ScanCursor>, D::Error> {
    ScanCursor::deserialize(d).map(Some)
}

fn scan_limit<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u16>, D::Error> {
    let limit = u16::deserialize(d)?;
    if (1..=MAX_LIMIT).contains(&limit) {
        Ok(Some(limit))
    } else {
        Err(de::Error::custom("limit must be in 1..=500"))
    }
}

/// A separate continuation for each listing. An unavailable listing can keep
/// its prior position even if the other listing has already been exhausted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanCursor {
    pub thalamus: ListingPosition,
    pub model_runner: ListingPosition,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ListingPosition {
    // Empty struct variants reject unexpected fields; unit variants would
    // silently discard them in an internally tagged enum.
    Start {},
    After { cursor: String },
    Exhausted {},
}

// The cursor payload is private; callers only relay the encoded string.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CursorPayload<T> {
    thalamus: T,
    model_runner: T,
}

impl Serialize for ScanCursor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let payload = CursorPayload {
            thalamus: &self.thalamus,
            model_runner: &self.model_runner,
        };
        let bytes = serde_json::to_vec(&payload).map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&format!("{CURSOR_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)))
    }
}

impl<'de> Deserialize<'de> for ScanCursor {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let cursor = String::deserialize(d)?;
        let malformed = || de::Error::custom("malformed import scan cursor");
        let encoded = cursor.strip_prefix(CURSOR_PREFIX).ok_or_else(malformed)?;
        let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| malformed())?;
        let CursorPayload {
            thalamus,
            model_runner,
        } = serde_json::from_slice(&bytes).map_err(|_| malformed())?;
        Ok(Self {
            thalamus,
            model_runner,
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectsParams {}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Source {
    // Unknown harnesses reach the handler so it can return `not_found`.
    pub harness: String,
    pub session: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CheckParams {
    pub import_id: String,
    pub source: Source,
    /// The check reads only `source`, so a caller may run it before the
    /// project or its Fonso exists. Older callers still send these; they are
    /// validated when present and otherwise unused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_agent_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectParams {
    pub import_id: String,
    pub project_id: String,
    pub folders: Vec<String>,
    /// Keys of more 0.49 projects to copy, as `import.projects` gives them in
    /// `id`. Left out when empty so requests from before keep their digest.
    #[serde(
        default,
        deserialize_with = "old_projects",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub old_projects: Vec<String>,
}

fn old_projects<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let ids = Vec::<String>::deserialize(d)?;
    // As many as Prefrontal's `import.start` takes for one project, so it never
    // has to split them over several requests.
    if ids.len() > 200 {
        return Err(de::Error::custom("old_projects has more than 200 ids"));
    }
    if ids.iter().any(|id| id.is_empty() || id.len() > 512) {
        return Err(de::Error::custom(
            "each old_projects id must be between 1 and 512 bytes",
        ));
    }
    Ok(ids)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RunParams {
    pub import_id: String,
    pub source: Source,
    pub destination: Destination,
    pub project_id: String,
    #[serde(deserialize_with = "agent_id")]
    pub agent_id: String,
    pub list: ListRef,
    pub floor: u64,
}

fn agent_id<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let id = String::deserialize(d)?;
    if id.is_empty() {
        return Err(de::Error::custom("agent_id is empty"));
    }
    Ok(id)
}

fn optional_agent_id<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    agent_id(d).map(Some)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Destination {
    pub harness: String,
    pub session: String,
    pub runner: String,
    /// Opaque to Magic Context; echoed to the caller on scan and already imported.
    pub session_ref: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ListRef {
    pub served_by: ServedBy,
    pub id: String,
    pub messages: u64,
    pub bytes: u64,
    #[serde(deserialize_with = "list_digest")]
    pub sha256: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ServedBy {
    Destination,
}

fn list_digest<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let digest = String::deserialize(d)?;
    if digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(digest)
    } else {
        Err(de::Error::custom(
            "list.sha256 must be 64 lowercase hex digits",
        ))
    }
}

/// A successful module reply frame. Refusals travel in error frames instead.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Reply<T> {
    pub result: T,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScanReply {
    pub store: OldStore,
    pub listings: Listings,
    #[serde(deserialize_with = "Option::deserialize")]
    pub opencode1_chats: Option<u64>,
    pub chats: Vec<ScanChat>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub next: Option<ScanCursor>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OldStore {
    pub state: StoreState,
    #[serde(deserialize_with = "Option::deserialize")]
    pub schema: Option<i64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StoreState {
    None,
    Plugin,
    Unreadable,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Listings {
    /// `ok` when both OpenCode 2's and Pi's chats are listed.
    pub thalamus: ListingStatus,
    pub model_runner: ListingStatus,
    /// Each program by itself, in the reply of `import.scan`. Replies of older
    /// versions don't have it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harnesses: Option<HarnessListings>,
}

/// Named as a chat's `harness` is. A program that is `unavailable` leaves the
/// chats of the others in the reply.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HarnessListings {
    pub opencode2: ListingStatus,
    pub pi: ListingStatus,
    #[serde(rename = "oh-my-pi")]
    pub oh_my_pi: ListingStatus,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ListingStatus {
    Ok,
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScanChat {
    pub harness: String,
    pub session: String,
    pub title: String,
    pub folder: String,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub messages: u64,
    pub subagent: Subagent,
    #[serde(deserialize_with = "Option::deserialize")]
    pub history: Option<History>,
    pub importable: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub reason: Option<ScanReason>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub code: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub imported: Option<Imported>,
    /// The release of its program that wrote the chat, where the listing knows
    /// it. OpenCode 1's own begin with `1.`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_version: Option<String>,
    /// The 0.49 projects the chat belonged to, to hand back in
    /// `import.project`'s `old_projects` without reading them. A folder's own
    /// key finds the project only while the folder has the Git history it had
    /// then. Left out when the store names none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub old_projects: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Subagent {
    No,
    Maybe,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct History {
    pub summaries: u64,
    pub highest_tag: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScanReason {
    Unsupported,
    Imported,
    Retired,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Imported {
    pub agent_id: String,
    pub session_ref: String,
    pub at_ms: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectsReply {
    pub store: OldStore,
    pub listings: Listings,
    /// The most recently used project with a folder first, at most 500.
    pub projects: Vec<OldProject>,
    /// Projects for which no folder was found, most recently used first (ties
    /// by `id`), at most 500.
    pub projects_without_folder: Vec<OldProjectWithoutFolder>,
    /// What is left in all projects whose folder wasn't found, including any
    /// beyond the 500 in `projects_without_folder`.
    pub without_folder: LeftToBring,
    /// Present, and `true`, only when `projects` or `projects_without_folder`
    /// held more than 500 projects. Projects past the cut in `projects` are
    /// not counted in `without_folder`; those past the cut in
    /// `projects_without_folder` still are.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// One 0.49 project with memories or notes no import has copied yet.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OldProject {
    /// The project's key in the 0.49 store. Callers pass it back in
    /// `import.project`'s `old_projects` without reading it.
    pub id: String,
    /// A folder that exists here and that `import.project` accepts for this
    /// project.
    pub folder: String,
    /// The folders of this project's chats, spelled as `import.scan` spells
    /// them, the most recently used first. Some may no longer exist. At most
    /// 50, and `folder` is always one of them.
    pub folders: Vec<String>,
    /// The members of `folders` known to be gone on a drive that is here, in
    /// the order of `folders`. Left out when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_folders: Vec<String>,
    /// The members of `folders` on a drive that isn't connected, in the order
    /// of `folders`. Never overlaps `missing_folders`. Left out when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreachable_folders: Vec<String>,
    pub memories: u64,
    pub notes: u64,
    pub last_used_ms: i64,
}

/// One 0.49 project with rows left to bring for which no folder was found.
/// Same fields as `OldProject` apart from `folder`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OldProjectWithoutFolder {
    pub id: String,
    pub folders: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_folders: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreachable_folders: Vec<String>,
    pub memories: u64,
    pub notes: u64,
    pub last_used_ms: i64,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LeftToBring {
    pub memories: u64,
    pub notes: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckReply {
    #[serde(deserialize_with = "check_ok")]
    pub ok: bool,
    pub floor: u64,
    pub summaries: u64,
}

fn check_ok<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    if bool::deserialize(d)? {
        Ok(true)
    } else {
        Err(de::Error::custom("a successful import.check has ok: true"))
    }
}

pub type ProjectReply = WorkReply<ProjectDone>;
pub type RunReply = WorkReply<RunDone>;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum WorkReply<T> {
    Running {
        state: RunningState,
        retry_after_ms: u64,
    },
    Done {
        done: T,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunningState {
    Running,
}

/// `memories`, `notes` and `user_memories` count the rows that were in use, as
/// `import.projects` counts them before the import. Archived and expired
/// memories and dismissed notes are copied, too, but not counted: a person
/// would see two different numbers for the same project.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectDone {
    pub memories: u64,
    pub notes: u64,
    pub primers: u64,
    pub commits: u64,
    pub user_memories: u64,
    pub already_present: ProjectCounts,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCounts {
    pub memories: u64,
    pub notes: u64,
    pub primers: u64,
    pub commits: u64,
    pub user_memories: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunDone {
    pub view: View,
    pub tag_checkpoint: u64,
    pub summaries: u64,
    pub summaries_left_out: u64,
    pub tail_messages: u64,
    pub queued_drops_applied: u64,
    pub tags_left_out: u64,
    pub tags_unresolved: u64,
    pub alignment_warnings: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "code", rename_all = "snake_case", deny_unknown_fields)]
pub enum Refusal {
    InvalidParams {
        message: String,
        detail: InvalidParamsDetail,
    },
    CallerForbidden {
        message: String,
    },
    NotPermitted {
        message: String,
    },
    StoreUnavailable {
        message: String,
        detail: Cause<StoreUnavailableCause>,
    },
    Busy {
        message: String,
        detail: BusyDetail,
    },
    RequestConflict {
        message: String,
    },
    ChatHeld {
        message: String,
    },
    NotFound {
        message: String,
        detail: NotFoundDetail,
    },
    AlreadyImported {
        message: String,
        detail: AlreadyImportedDetail,
    },
    ChatRetired {
        message: String,
    },
    TargetExists {
        message: String,
    },
    FolderKeyUnavailable {
        message: String,
        detail: FolderKeyDetail,
    },
    ListUnreadable {
        message: String,
    },
    NumbersMismatch {
        message: String,
        detail: NumbersMismatchDetail,
    },
    ListMismatch {
        message: String,
        detail: Cause<ListMismatchCause>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InvalidParamsDetail {
    pub field: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Cause<T> {
    pub cause: T,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StoreUnavailableCause {
    SplitMissing,
    Unreadable,
    SnapshotFailed,
    MigrationFailed,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ListMismatchCause {
    OrdinalUnanchored,
    RenumberConflict,
    InvalidMessages,
    NotAtNewest,
    OrderDiffers,
    AddedRowFirst,
    OrdinalUnmapped,
    InteriorGap,
    PiAlignmentFallback,
    MixedHistoryOverlap,
    OmpOffsetConflict,
    Opencode1OrderUnavailable,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BusyDetail {
    pub retry_after_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NotFoundDetail {
    pub harness: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AlreadyImportedDetail {
    pub import_id: String,
    pub agent_id: String,
    pub session_ref: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FolderKeyDetail {
    pub folder: String,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NumbersMismatchDetail {
    pub floor: u64,
}
