//! A replicated change on the wire: its hub subject, its message id, the
//! body that is sealed, the additional data the seal is bound to, and the
//! envelope the hub stores.
//!
//! The body is a full snapshot of the row's replicated fields, never a
//! diff, so a computer that missed a message still converges on the next:
//! `{kind, global_id, revision, base_revision, change, writer, snapshot}`.
//! A delete carries no snapshot. The body is sealed with the vault's fleet
//! epoch key before it leaves ck-mc ([`super::seal`]), bound to
//! `{"global_id", "revision", "subject", "v": "ck-memory/v1"}` in RFC 8785
//! form, as agreed with the vault (`fleet-epoch-magic-context-vectors-v1`).
//! The hub stores only the envelope: the ids a receiver needs to rebuild
//! that binding, and the ciphertext.

pub use mc_db::replica_writer::{decode, encode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The version the seal's additional data names.
pub const AAD_VERSION: &str = "ck-memory/v1";

/// A sealed envelope larger than this is not published: the hub's stream
/// takes messages of at most 64 KiB.
pub const MAX_ENVELOPE_BYTES: usize = 60 * 1024;

pub use crate::memory_writes::replica_ids::{global_id, store_of};

/// The JetStream message id, `<global id>@<revision>/<store id>`, the store
/// id being the sending store's. Two computers' changes of one row at the
/// same revision are two messages, and both are stored; the stream's order
/// decides between them ([`super::apply`]). A publish sent again after an
/// unconfirmed one carries the same id, so the hub stores it once.
pub fn message_id(global_id: &str, revision: i64, store_id: &str) -> String {
    format!("{global_id}@{revision}/{store_id}")
}

/// The hub subject of a row: project memories and primers under their
/// project, workspace memories under their workspace, agent memories under
/// their durable agent id, and global memories and observations under `all`.
/// An owner outside the subject lexicon can't be addressed.
pub fn subject(kind: &str, level: Option<&str>, owner: &str) -> Result<String, String> {
    use cortexkit_bus_naming::federation as hub;
    let (kind, owner) = match (kind, level) {
        ("memory", Some("project")) => (hub::MEMORY_KIND_PROJECT, owner),
        ("memory", Some("workspace")) => (hub::MEMORY_KIND_WORKSPACE, owner),
        ("memory", Some("agent")) => (hub::MEMORY_KIND_AGENT, owner),
        ("memory", Some("global")) => (hub::MEMORY_KIND_GLOBAL, "all"),
        ("observation", _) => (hub::MEMORY_KIND_OBSERVATION, "all"),
        ("primer", _) => (hub::MEMORY_KIND_PRIMER, owner),
        (kind, level) => {
            return Err(format!(
                "no subject for kind {kind} at level {}",
                level.unwrap_or("none")
            ))
        }
    };
    hub::hub_memory_subject(kind, owner).map_err(|error| error.to_string())
}

/// The additional data a message's seal is bound to, in RFC 8785 form.
pub fn aad(global_id: &str, revision: i64, subject: &str) -> Vec<u8> {
    #[derive(Serialize)]
    struct Aad<'a> {
        global_id: &'a str,
        revision: i64,
        subject: &'a str,
        v: &'static str,
    }
    serde_jcs::to_vec(&Aad {
        global_id,
        revision,
        subject,
        v: AAD_VERSION,
    })
    .expect("the additional data serializes")
}

/// Who wrote a change: the computer's box id, for the journal and the apps,
/// the store id of the store that sent it (the one its message id names),
/// and the writer's actor. `dreamer_epoch` is, on a dreamer change, the
/// generation of the dreamer lease of the changed row's role that the run
/// held; receivers skip one older than that row's fence
/// ([`super::apply`]). It is absent on every other change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Writer {
    pub box_id: String,
    #[serde(default)]
    pub store_id: String,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dreamer_epoch: Option<i64>,
}

/// The sealed body of one message.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Body {
    pub kind: String,
    pub global_id: String,
    pub revision: i64,
    pub base_revision: i64,
    /// `create`, `update`, `merge`, `archive`, `restore`, `metadata` or
    /// `delete`, for the journal and the apps; applying never depends on it.
    pub change: String,
    pub writer: Writer,
    /// The row's replicated fields; absent on a delete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Map<String, Value>>,
    /// What an archived memory returns to when it is restored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_before_archive: Option<String>,
    /// The sender's history protects this memory as edited by the person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_edited: Option<bool>,
}

/// The body's text is memory content: never printed.
impl std::fmt::Debug for Body {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Body")
            .field("kind", &self.kind)
            .field("global_id", &self.global_id)
            .field("revision", &self.revision)
            .field("change", &self.change)
            .finish_non_exhaustive()
    }
}

impl Body {
    /// The body in RFC 8785 form, the bytes that are sealed.
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_jcs::to_vec(self).expect("a body serializes")
    }
}

/// A pending message stores its extension fields alongside the frozen row
/// so a retry never reads them from a newer revision of the memory.
pub(super) fn take_archive_status(snapshot: &mut Option<Map<String, Value>>) -> Option<String> {
    snapshot
        .as_mut()?
        .remove(mc_db::replica_writer::snapshot::STATUS_BEFORE_ARCHIVE)?
        .as_str()
        .map(str::to_owned)
}

pub(super) fn take_person_edit(snapshot: &mut Option<Map<String, Value>>) -> Option<bool> {
    snapshot
        .as_mut()?
        .remove(mc_db::replica_writer::snapshot::PERSON_EDITED)?
        .as_bool()
}

/// What the hub stores for one message: the ids that rebuild the seal's
/// binding, in the clear (the message id names them too), and the vault's
/// seal of the body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub global_id: String,
    pub revision: i64,
    pub epoch: u64,
    pub nonce: String,
    pub ciphertext: String,
}

impl Envelope {
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_jcs::to_vec(self).expect("an envelope serializes")
    }
}
