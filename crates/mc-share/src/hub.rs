//! Operations the course uses from the two independent hub streams.
//! An ambiguous write is not a failed write: callers must be able to resolve
//! it by reading the same stream without assuming an acknowledgement arrived.

use std::future::Future;

/// A request whose transport did not return usable information. For a write,
/// the stream may already have applied it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unavailable {
    /// The request had no usable answer and may have taken effect already.
    NoAnswer,
    /// The session is over: its connection ended, or the hub was restarted or
    /// put back. A request that hadn't left will not be sent on another
    /// connection; one that had left may have taken effect before.
    SessionOver,
}

/// A connection incarnation. It may be bound again for a later step, but
/// cannot silently be exchanged for a live token by the transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionId(pub u64);

/// Result of a publication whose response was received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Published {
    /// Seen by the stream, but not yet seen by this computer's reader.
    Accepted(u64),
    /// Refused before it could displace an existing entry.
    Full,
    /// The condition on the head's number did not match.
    Conflict,
}

/// Tail statistics for the observed mailbox incarnation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mailbox {
    /// Creation time; keeps its old value on backup restore.
    pub created: u64,
    /// First surviving message. For an empty stream this is `last + 1`.
    pub first: u64,
    /// Time of the first surviving message in Unix milliseconds, if any.
    pub first_at: Option<i64>,
    /// Highest assigned number, including after a prefix was purged.
    pub last: u64,
    /// Stream admission limit in bytes.
    pub capacity: usize,
    /// Current bytes in the stream as reported by the server.
    pub bytes: usize,
}

/// A numbered mailbox record, still in its original envelope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// The mailbox sequence number.
    pub number: u64,
    /// Publication id for cursor validation and short-window deduplication.
    pub id: String,
    /// Exact stored bytes, sufficient to carry the message without its key.
    pub bytes: Vec<u8>,
}

/// The head's stream number conditions replacement; it is not a row priority
/// or coverage proof. The sealed bytes are independently needed for both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredHead {
    /// The number used as the condition for replacing this head.
    pub number: u64,
    /// The stored envelope.
    pub bytes: Vec<u8>,
}

/// One full-set part subject. The file id ensures a subject never gets reused
/// by a later attempt.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PartName {
    /// Random file identity.
    pub file: String,
    /// Zero-based index of the part within the file.
    pub index: u32,
}

/// Byte counts for the full-set stream. Other writers can act between this
/// observation and a subsequent upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileSpace {
    /// Stream admission limit, including the current head.
    pub capacity: usize,
    /// Bytes currently in the stream, including unfinished uploads.
    pub used: usize,
}

/// The session factory. A restore or reconnection ends the old session and
/// fences every request in it, including requests queued by the transport.
pub trait Hub {
    /// The operations bound to one specific connection incarnation.
    type Connection<'a>: Session
    where
        Self: 'a;

    /// Open a new connection. It must not continue requests from an ended one.
    fn connect(&mut self) -> impl Future<Output = Result<SessionId, Unavailable>> + Send;

    /// Address a previously opened session. Calls on an ended session return
    /// `SessionOver` without applying any new operations.
    fn session(&mut self, id: SessionId) -> Self::Connection<'_>;
}

/// Operations scoped to one connection. `Err` is retryable or ambiguous;
/// `None` is successful observation of absence, not a transport failure.
pub trait Session: Send {
    /// Publish only on this computer's subject, with short-window deduplication
    /// by `id`. A dedup hit returns the original assigned number.
    fn publish(
        &mut self,
        box_id: &str,
        id: &str,
        bytes: &[u8],
    ) -> impl Future<Output = Result<Published, Unavailable>> + Send;

    /// Read the next message on a named reader started at `from`. Without
    /// `restart`, another instance with the same reader name may have advanced it.
    fn next(
        &mut self,
        box_id: &str,
        from: u64,
        restart: bool,
    ) -> impl Future<Output = Result<Option<Message>, Unavailable>> + Send;

    /// Look up a single message without disturbing a shared reader.
    fn message(
        &mut self,
        number: u64,
    ) -> impl Future<Output = Result<Option<Message>, Unavailable>> + Send;

    /// Observe the stream using only the server's aggregate counters.
    fn mailbox(&mut self) -> impl Future<Output = Result<Mailbox, Unavailable>> + Send;

    /// Purge messages through the supplied inclusive coverage boundary.
    fn purge_mailbox(
        &mut self,
        through: u64,
    ) -> impl Future<Output = Result<(), Unavailable>> + Send;

    /// Read the current full-set head and its conditional-write token.
    fn head(&mut self) -> impl Future<Output = Result<Option<StoredHead>, Unavailable>> + Send;

    /// Install a head only if the expected number is still current. `None`
    /// means there is no head yet, not an unconditional replacement.
    fn replace_head(
        &mut self,
        expected: Option<u64>,
        bytes: &[u8],
    ) -> impl Future<Output = Result<Published, Unavailable>> + Send;

    /// Fence cleanup without installing another file. No caller-supplied
    /// bytes reach the conditional write: only the installed head is edited.
    fn clear_previous(
        &mut self,
        expected: u64,
        seal: &(impl crate::wire::Seal + Sync),
    ) -> impl Future<Output = Result<Published, Unavailable>> + Send {
        async move {
            let Some(stored) = self.head().await?.filter(|head| head.number == expected) else {
                return Ok(Published::Conflict);
            };
            let (file, mut head) = crate::wire::open_head(seal, &stored.bytes)
                .await
                .map_err(|_| Unavailable::NoAnswer)?;
            let epoch = crate::wire::header(&stored.bytes)
                .map_err(|_| Unavailable::NoAnswer)?
                .key_epoch;
            let bytes = if head.previous.take().is_some() {
                crate::wire::encode_head(seal, epoch, &file, &head)
                    .await
                    .map_err(|_| Unavailable::NoAnswer)?
            } else {
                stored.bytes
            };
            self.replace_head(Some(expected), &bytes).await
        }
    }

    /// Inspect full-set byte use before uploading one more part.
    fn file_space(&mut self) -> impl Future<Output = Result<FileSpace, Unavailable>> + Send;

    /// Upload immutable data at a unique part subject without evicting any
    /// previously uploaded bytes if the stream is full.
    fn upload(
        &mut self,
        name: &PartName,
        bytes: &[u8],
    ) -> impl Future<Output = Result<Published, Unavailable>> + Send;

    /// Read one part by subject; absence can be distinguished from corruption.
    fn part(
        &mut self,
        name: &PartName,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Unavailable>> + Send;

    /// List current part subjects. Before purging from this list, the caller
    /// must replace the head conditional on the head it observed.
    fn list_parts(&mut self) -> impl Future<Output = Result<Vec<PartName>, Unavailable>> + Send;

    /// Delete one explicitly listed part, not whatever new parts may have
    /// appeared since the list was made.
    fn purge_part(
        &mut self,
        name: &PartName,
    ) -> impl Future<Output = Result<(), Unavailable>> + Send;
}
