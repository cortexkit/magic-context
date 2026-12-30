//! Encoding and seal bindings for the mailbox and the full-set stream.
//! An unavailable key or format is not evidence that the underlying bytes
//! are damaged, and callers can relay such a message without opening it.

use std::{fmt, future::Future};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use miniz_oxide::{deflate::compress_to_vec_zlib, inflate::decompress_to_vec_zlib_with_limit};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::Version;

/// The largest complete mailbox envelope, including its seal.
pub const MAX_MESSAGE: usize = 192 * 1024;
/// The largest complete full-set envelope. There is room for a mailbox
/// envelope plus its base64 wrapper and a second seal.
pub const MAX_PART: usize = 512 * 1024;
/// Space reserved in the full-set stream so a replacement head always fits.
pub const HEAD_RESERVE: usize = 64 * 1024;
/// When batching several rows rather than sending one large row alone.
pub const TARGET_MESSAGE: usize = 48_000;
/// Bound the number of row updates in a mailbox message independently of size.
pub const MESSAGE_ROWS: usize = 64;
/// Preferred size for a part before falling back to one large record.
pub const TARGET_PART: usize = 90_000;
/// Version of the section layout and the meaning of its required fields.
pub const FORMAT: u16 = 1;
/// Maximum provider overhead. Even an incompressible, maximum-size mailbox
/// envelope still fits in a part after base64 and another seal of this size.
pub const MAX_SEAL_GROWTH: usize = 64 * 1024;

/// Why an envelope could not be opened or made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Opaque to this program, but a newer program may still understand it.
    Unsupported,
    /// The fleet key may arrive later or be present on another computer.
    MissingKey,
    /// Not valid with the correct key and the advertised format.
    Broken,
    /// An infrastructure failure that does not classify the stored bytes.
    Unavailable,
    /// The encoded record would exceed the stream's single-message limit.
    TooLarge,
}

/// The fleet key service. The core supplies the bytes to authenticate, and
/// never implements or depends on a particular encryption algorithm.
pub trait Seal {
    /// The newest epoch for which this computer can seal a new envelope.
    fn newest_key(&self) -> Option<u64>;

    /// Seal compressed plaintext for the given key and additional data. The
    /// returned bytes include any nonce or provider header needed to open it
    /// and must not grow the plaintext by more than `MAX_SEAL_GROWTH` bytes.
    fn seal(
        &self,
        epoch: u64,
        aad: &[u8],
        plaintext: &[u8],
    ) -> impl Future<Output = Result<Vec<u8>, Error>> + Send;

    /// Open with exactly this epoch and binding. A failed authentication is
    /// `Broken`; absence of the key is `MissingKey`.
    fn open(
        &self,
        epoch: u64,
        aad: &[u8],
        ciphertext: &[u8],
    ) -> impl Future<Output = Result<Vec<u8>, Error>> + Send;
}

/// Mailbox number and identity used together so a restored stream cannot
/// silently reuse a cursor for a different message.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    /// The last number read or covered; zero is the untouched origin.
    pub number: u64,
    /// Absent if the boundary message is no longer available.
    pub id: Option<String>,
}

/// Coordinates for retrieving the parts of a full set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRef {
    /// Random id; parts are never reused for a different file.
    pub file: String,
    /// Number of parts, addressed from zero.
    pub parts: u32,
}

/// A checked full-set head. The numbering fields are public and authenticated;
/// the rest of the fields are sealed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Head {
    /// The lineage within which mailbox position numbers can be compared.
    pub line: String,
    /// The mailbox's creation time when this file was written.
    pub created: u64,
    /// The final mailbox number covered by this file.
    pub at: u64,
    /// The identity of the message at that number, if available.
    pub at_id: Option<String>,
    /// Up to 64 predecessor ids on the same line, newest first.
    pub chain: Vec<String>,
    /// Number of part subjects that the authenticated head commits to.
    pub parts: u32,
    /// Count of versions written in its parts.
    pub rows: u64,
    /// The preceding file, kept for repair when a current part is damaged.
    pub previous: Option<FileRef>,
    /// Recent sealed content digests for messages opened or found broken with
    /// their key present. Omission alone does not prove settlement.
    #[serde(default)]
    pub settled: Vec<String>,
    /// The writer's clock when it made the file.
    pub written_at: i64,
    /// Evidence supplied by the old stream importer, not interpreted here.
    pub old_stream: Option<Value>,
    /// Members understood by a newer writer are relayed without changes.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Head {
    /// The point through which this file substitutes for the mailbox.
    pub fn position(&self) -> Position {
        Position {
            number: self.at,
            id: self.at_id.clone(),
        }
    }
}

/// Mailbox coordinates needed even when the head's sealing key is missing.
/// The complete tuple is bound to the head's seal as additional data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadNumbers {
    /// The lineage within which mailbox positions can be compared.
    pub line: String,
    /// Mailbox creation time at the checkpoint.
    pub created: u64,
    /// The final number covered by the file.
    pub at: u64,
    /// The identity of the covered message, if known.
    pub at_id: Option<String>,
    /// Recent ancestors on this line, so opaque successor files can prove
    /// they extend the head a reader previously saw.
    pub chain: Vec<String>,
}

impl HeadNumbers {
    /// The covered mailbox position and its witness.
    pub fn position(&self) -> Position {
        Position {
            number: self.at,
            id: self.at_id.clone(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct HeadBody {
    parts: u32,
    rows: u64,
    previous: Option<FileRef>,
    #[serde(default)]
    settled: Vec<String>,
    written_at: i64,
    old_stream: Option<Value>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// A mailbox envelope that must survive intact when the writer cannot read it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Carried {
    /// The original number, not a cursor into the current mailbox lineage.
    pub number: u64,
    /// Publication id of the mailbox evidence, independent of the content name.
    pub id: String,
    /// Time of first observation, used for health reporting.
    pub since: i64,
    /// The exact original envelope, including any unknown header members.
    #[serde(with = "binary")]
    pub bytes: Vec<u8>,
    /// Uninterpreted fields travel alongside the bytes.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl fmt::Debug for Carried {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Carried")
            .field("number", &self.number)
            .field("id", &self.id)
            .field("len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

impl Carried {
    /// Identify the sealed content, independently of its publication id.
    pub fn digest(&self) -> String {
        digest(&self.bytes)
    }
}

/// A content name that stays stable while the original envelope is relayed.
/// A bit change produces a different settlement name, not a bad copy of the
/// same named content.
pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

mod binary {
    use super::*;

    pub(super) fn serialize<S: serde::Serializer>(
        bytes: &[u8],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(String::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

/// A self-contained full-set part. One bad part need not stop recovery from
/// the other parts or the preceding file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    /// Immutable replicated versions.
    pub versions: Vec<Version>,
    /// Mailbox envelopes still opaque to the writer.
    pub carried: Vec<Carried>,
}

/// The public portion of a wire envelope, read before selecting a key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    /// Versions outside this program's format are never interpreted.
    pub v: u16,
    /// Fleet key used for this envelope.
    pub key_epoch: u64,
    /// A head exposes the file id so a lost CAS response can be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// A head exposes the line to readers without its key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    /// The associated mailbox creation time of a head.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<u64>,
    /// A head's covered mailbox boundary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    /// The message id at the head's covered boundary, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at_id: Option<String>,
    /// The head's same-line ancestor list, absent from messages and parts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chain: Option<Vec<String>>,
}

impl Header {
    /// Read the head numbering tuple before its body can be opened.
    pub fn head_numbers(&self) -> Option<HeadNumbers> {
        Some(HeadNumbers {
            line: self.line.clone()?,
            created: self.created?,
            at: self.at?,
            at_id: self.at_id.clone(),
            chain: self.chain.clone().filter(|chain| chain.len() <= 64)?,
        })
    }
}

#[derive(Serialize)]
#[serde(tag = "purpose", rename_all = "snake_case")]
enum Binding<'a> {
    Message,
    Part {
        file: &'a str,
        index: u32,
    },
    Head {
        file: &'a str,
        #[serde(flatten)]
        numbers: &'a HeadNumbers,
    },
}

impl Binding<'_> {
    fn aad(&self, header: &Header) -> Result<Vec<u8>, Error> {
        serde_json::to_vec(&("ck-shared-memory", header.v, header.key_epoch, self))
            .map_err(|_| Error::Broken)
    }
}

/// Parse the clear header without opening the sealed bytes. Unknown formats
/// are classified separately from damaged envelopes.
pub fn header(bytes: &[u8]) -> Result<Header, Error> {
    split(bytes).map(|(header, _)| header)
}

fn split(bytes: &[u8]) -> Result<(Header, &[u8]), Error> {
    #[derive(Deserialize)]
    struct Format {
        v: u16,
    }
    let len = bytes
        .get(..4)
        .map(|len| u32::from_be_bytes(len.try_into().expect("four header bytes")) as usize)
        .ok_or(Error::Broken)?;
    let after_len = &bytes[4..];
    let metadata = after_len.get(..len).ok_or(Error::Broken)?;
    let format: Format = serde_json::from_slice(metadata).map_err(|_| Error::Broken)?;
    if format.v != FORMAT {
        return Err(Error::Unsupported);
    }
    let header = serde_json::from_slice(metadata).map_err(|_| Error::Broken)?;
    Ok((header, &after_len[len..]))
}

fn compress<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, Error> {
    let json = serde_json::to_vec(value).map_err(|_| Error::Broken)?;
    Ok(compress_to_vec_zlib(&json, 1))
}

async fn encode(
    sealer: &impl Seal,
    epoch: u64,
    binding: Binding<'_>,
    compressed: &[u8],
    limit: usize,
) -> Result<Vec<u8>, Error> {
    let mut header = Header {
        v: FORMAT,
        key_epoch: epoch,
        file: None,
        line: None,
        created: None,
        at: None,
        at_id: None,
        chain: None,
    };
    if let Binding::Head { file, numbers } = binding {
        header.file = Some(file.to_owned());
        header.line = Some(numbers.line.clone());
        header.created = Some(numbers.created);
        header.at = Some(numbers.at);
        header.at_id = numbers.at_id.clone();
        header.chain = Some(numbers.chain.clone());
    }
    let aad = binding.aad(&header)?;
    let ciphertext = sealer.seal(epoch, &aad, compressed).await?;
    if ciphertext.len().saturating_sub(compressed.len()) > MAX_SEAL_GROWTH {
        return Err(Error::TooLarge);
    }
    let metadata = serde_json::to_vec(&header).map_err(|_| Error::Broken)?;
    if 4 + metadata.len() + ciphertext.len() > limit {
        return Err(Error::TooLarge);
    }
    let mut bytes = (metadata.len() as u32).to_be_bytes().to_vec();
    bytes.extend(metadata);
    bytes.extend(ciphertext);
    Ok(bytes)
}

async fn decode<T: DeserializeOwned>(
    sealer: &impl Seal,
    binding: Binding<'_>,
    bytes: &[u8],
    limit: usize,
) -> Result<T, Error> {
    if bytes.len() > limit {
        return Err(Error::TooLarge);
    }
    let (header, ciphertext) = split(bytes)?;
    let aad = binding.aad(&header)?;
    let compressed = sealer.open(header.key_epoch, &aad, ciphertext).await?;
    // Deflate can expand by at most about 1032x (258 bytes per two bits).
    let limit = compressed.len().saturating_mul(1032);
    let json = decompress_to_vec_zlib_with_limit(&compressed, limit).map_err(|_| Error::Broken)?;
    serde_json::from_slice(&json).map_err(|_| Error::Broken)
}

pub(crate) fn singleton_fits(version: &Version) -> Result<bool, Error> {
    let header = Header {
        v: FORMAT,
        key_epoch: u64::MAX,
        file: None,
        line: None,
        created: None,
        at: None,
        at_id: None,
        chain: None,
    };
    let metadata = serde_json::to_vec(&header).map_err(|_| Error::Broken)?;
    let compressed = compress(std::slice::from_ref(version))?;
    Ok(bounded_message_fits(metadata.len(), compressed.len()))
}

fn bounded_message_fits(header: usize, compressed: usize) -> bool {
    compressed <= MAX_MESSAGE.saturating_sub(4 + header + MAX_SEAL_GROWTH)
}

#[cfg(test)]
mod message_bound_tests {
    use super::*;

    #[test]
    fn a_single_message_includes_the_widest_epoch_and_accepts_the_exact_bound() {
        let header = serde_json::to_vec(&Header {
            v: FORMAT,
            key_epoch: u64::MAX,
            file: None,
            line: None,
            created: None,
            at: None,
            at_id: None,
            chain: None,
        })
        .unwrap();
        assert!(std::str::from_utf8(&header)
            .unwrap()
            .contains("18446744073709551615"));
        let budget = MAX_MESSAGE - 4 - header.len() - MAX_SEAL_GROWTH;
        assert!(bounded_message_fits(header.len(), budget));
        assert!(!bounded_message_fits(header.len(), budget + 1));
    }

    #[test]
    fn fit_uses_the_compressed_singleton_not_the_length_of_its_text() {
        let mut state = 0x1234_5678_9abc_def0_u64;
        let noise: String = (0..256 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                char::from(33 + (state % 90) as u8)
            })
            .collect();
        let version = |text: &str| crate::tests::body("a", crate::Rank::default(), text, &[]);
        assert!(singleton_fits(&version(&"a".repeat(noise.len()))).unwrap());
        assert!(!singleton_fits(&version(&noise)).unwrap());
    }
}

/// Encode a mailbox envelope. The whole envelope, not just its JSON body,
/// counts toward the limit that determines whether a row may leave.
pub async fn encode_message(
    sealer: &impl Seal,
    epoch: u64,
    versions: &[Version],
) -> Result<Vec<u8>, Error> {
    if versions.len() > MESSAGE_ROWS {
        return Err(Error::TooLarge);
    }
    let limit = if versions.len() > 1 {
        TARGET_MESSAGE
    } else {
        MAX_MESSAGE
    };
    encode(sealer, epoch, Binding::Message, &compress(versions)?, limit).await
}

/// Open the sealed contents of a mailbox message or an unchanged carried copy.
pub async fn open_message(sealer: &impl Seal, bytes: &[u8]) -> Result<Vec<Version>, Error> {
    let versions: Vec<Version> = decode(sealer, Binding::Message, bytes, MAX_MESSAGE).await?;
    if versions.len() > MESSAGE_ROWS || versions.iter().any(|version| !version.valid()) {
        return Err(Error::Broken);
    }
    Ok(versions)
}

/// Encode one part, binding its file and ordinal. The total is not known
/// until the writer finishes reading the snapshot.
pub async fn encode_part(
    sealer: &impl Seal,
    epoch: u64,
    file: &str,
    index: u32,
    part: &Part,
) -> Result<Vec<u8>, Error> {
    encode(
        sealer,
        epoch,
        Binding::Part { file, index },
        &compress(part)?,
        MAX_PART,
    )
    .await
}

/// Open one part under exactly the coordinates published by the head.
pub async fn open_part(
    sealer: &impl Seal,
    file: &FileRef,
    index: u32,
    bytes: &[u8],
) -> Result<Part, Error> {
    if index >= file.parts {
        return Err(Error::Broken);
    }
    let part: Part = decode(
        sealer,
        Binding::Part {
            file: &file.file,
            index,
        },
        bytes,
        MAX_PART,
    )
    .await?;
    if part.versions.iter().any(|version| !version.valid())
        || part
            .carried
            .iter()
            .any(|message| message.bytes.len() > MAX_MESSAGE)
    {
        return Err(Error::Broken);
    }
    Ok(part)
}

/// Encode the head and authenticate the public mailbox coordinates along
/// with the file identity and key epoch.
pub async fn encode_head(
    sealer: &impl Seal,
    epoch: u64,
    file: &str,
    head: &Head,
) -> Result<Vec<u8>, Error> {
    let numbers = HeadNumbers {
        line: head.line.clone(),
        created: head.created,
        at: head.at,
        at_id: head.at_id.clone(),
        chain: head.chain.clone(),
    };
    let body = HeadBody {
        parts: head.parts,
        rows: head.rows,
        previous: head.previous.clone(),
        settled: head.settled.clone(),
        written_at: head.written_at,
        old_stream: head.old_stream.clone(),
        extra: head.extra.clone(),
    };
    encode(
        sealer,
        epoch,
        Binding::Head {
            file,
            numbers: &numbers,
        },
        &compress(&body)?,
        HEAD_RESERVE,
    )
    .await
}

/// Open the head and return the identity authenticated by its seal.
pub async fn open_head(sealer: &impl Seal, bytes: &[u8]) -> Result<(String, Head), Error> {
    let header = header(bytes)?;
    let numbers = header.head_numbers().ok_or(Error::Broken)?;
    let file = header.file.ok_or(Error::Broken)?;
    let body: HeadBody = decode(
        sealer,
        Binding::Head {
            file: &file,
            numbers: &numbers,
        },
        bytes,
        HEAD_RESERVE,
    )
    .await?;
    let head = Head {
        line: numbers.line,
        created: numbers.created,
        at: numbers.at,
        at_id: numbers.at_id,
        chain: numbers.chain,
        parts: body.parts,
        rows: body.rows,
        previous: body.previous,
        settled: body.settled,
        written_at: body.written_at,
        old_stream: body.old_stream,
        extra: body.extra,
    };
    Ok((file, head))
}
