use std::{
    collections::{BTreeSet, HashMap},
    time::Duration,
};

use async_nats::{
    header,
    jetstream::{self, stream, ErrorCode},
    HeaderMap,
};
use cortexkit_bus_naming::federation::{
    hub_memory_box_subject, hub_memory_file_part_subject, BoxId, HUB_MEMORY_BOX_STREAM,
    HUB_MEMORY_BOX_SUBJECT, HUB_MEMORY_FILE_HEAD_SUBJECT, HUB_MEMORY_FILE_STREAM,
    HUB_MEMORY_FILE_SUBJECT,
};
use mc_share::{
    hub::{FileSpace, Mailbox, Message, PartName, Published, Session, StoredHead, Unavailable},
    wire,
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    connection::{Connection, REQUEST, UPLOAD},
    protocol::{api, decode_reply, Reply},
    NatsSession,
};

async fn publish(
    connection: &Connection,
    stream: &str,
    subject: String,
    mut headers: HeaderMap,
    bytes: &[u8],
    limit: Duration,
) -> Result<Published, Unavailable> {
    headers.insert(header::NATS_EXPECTED_STREAM, stream);
    let reply: Reply<jetstream::publish::PublishAck> = decode_reply(
        connection
            .request(subject, bytes, Some(headers), limit)
            .await?,
    )?;
    match reply {
        Reply::Value(ack) if ack.stream == stream && ack.sequence != 0 => {
            Ok(Published::Accepted(ack.sequence))
        }
        Reply::Error { error } if error.error_code() == ErrorCode::STREAM_WRONG_LAST_SEQUENCE => {
            Ok(Published::Conflict)
        }
        // This error code also covers disk failures and other limits, which
        // cannot be used as evidence that the byte limit refused the write.
        Reply::Error { error }
            if error.error_code() == ErrorCode::STREAM_STORE_FAILED
                && error.to_string().starts_with("maximum bytes exceeded") =>
        {
            Ok(Published::Full)
        }
        _ => Err(Unavailable::NoAnswer),
    }
}

#[derive(Deserialize)]
struct Get {
    message: stream::RawMessage,
}

async fn get(
    connection: &Connection,
    stream: &str,
    arguments: serde_json::Value,
) -> Result<Option<jetstream::message::StreamMessage>, Unavailable> {
    // The stream leader can distinguish an absent message from an absent
    // stream. Direct gets can also answer from a replica behind the leader.
    match api::<Get>(connection, format!("STREAM.MSG.GET.{stream}"), arguments).await? {
        Reply::Value(answer) => answer
            .message
            .try_into()
            .map(Some)
            .map_err(|_| Unavailable::NoAnswer),
        Reply::Error { error } if error.error_code() == ErrorCode::NO_MESSAGE_FOUND => Ok(None),
        Reply::Error { .. } => Err(Unavailable::NoAnswer),
    }
}

fn part_subject(name: &PartName) -> Result<String, Unavailable> {
    hub_memory_file_part_subject(&name.file, name.index).map_err(|_| Unavailable::NoAnswer)
}

fn parse_part(subject: &str) -> Result<PartName, Unavailable> {
    let mut tokens = subject.rsplit('.');
    let index = tokens
        .next()
        .and_then(|token| token.parse().ok())
        .ok_or(Unavailable::NoAnswer)?;
    let file = tokens.next().ok_or(Unavailable::NoAnswer)?.to_owned();
    let name = PartName { file, index };
    if part_subject(&name)? == subject {
        Ok(name)
    } else {
        Err(Unavailable::NoAnswer)
    }
}

pub(crate) fn message(
    subject: &str,
    number: u64,
    headers: &HeaderMap,
    payload: &[u8],
) -> Result<Message, Unavailable> {
    let id = headers
        .get(header::NATS_MESSAGE_ID)
        .ok_or(Unavailable::NoAnswer)?;
    let mailbox_subject = subject
        .rsplit_once('.')
        .and_then(|(_, token)| BoxId::parse(token).ok())
        .is_some_and(|box_id| hub_memory_box_subject(&box_id) == subject);
    if !mailbox_subject || number == 0 || payload.len() > wire::MAX_MESSAGE {
        return Err(Unavailable::NoAnswer);
    }
    Ok(Message {
        number,
        id: id.as_str().into(),
        bytes: payload.to_vec(),
    })
}

async fn file_message(
    connection: &Connection,
    subject: &str,
) -> Result<Option<StoredHead>, Unavailable> {
    get(
        connection,
        HUB_MEMORY_FILE_STREAM,
        json!({"last_by_subj": subject}),
    )
    .await?
    .map(|record| {
        if record.subject.as_str() != subject
            || record.payload.len() > wire::MAX_PART
            || record.sequence == 0
        {
            return Err(Unavailable::NoAnswer);
        }
        Ok(StoredHead {
            number: record.sequence,
            bytes: record.payload.to_vec(),
        })
    })
    .transpose()
}

#[derive(Deserialize)]
struct Page {
    total: usize,
    offset: usize,
    state: PageState,
}

#[derive(Deserialize)]
struct PageState {
    last_seq: u64,
    messages: u64,
    #[serde(default)]
    subjects: HashMap<String, usize>,
}

async fn parts(connection: &Connection) -> Result<Vec<PartName>, Unavailable> {
    let mut offset = 0;
    let mut seen = BTreeSet::new();
    let mut snapshot = None;
    loop {
        let Page {
            total,
            offset: returned_offset,
            state,
        } = api(
            connection,
            format!("STREAM.INFO.{HUB_MEMORY_FILE_STREAM}"),
            json!({"subjects_filter": HUB_MEMORY_FILE_SUBJECT, "offset": offset}),
        )
        .await?
        .value()?;
        let stamp = (state.last_seq, state.messages, total);
        // Insertions or purges can shift the offsets. Don't use a partial list
        // when two pages are from different versions of the stream.
        if returned_offset != offset
            || snapshot
                .replace(stamp)
                .is_some_and(|earlier| earlier != stamp)
        {
            return Err(Unavailable::NoAnswer);
        }
        if state.subjects.is_empty() && state.messages != 0 {
            return Err(Unavailable::NoAnswer);
        }
        offset += state.subjects.len();
        for subject in state.subjects.into_keys() {
            if subject != HUB_MEMORY_FILE_HEAD_SUBJECT && !seen.insert(parse_part(&subject)?) {
                return Err(Unavailable::NoAnswer);
            }
        }
        if offset > total {
            return Err(Unavailable::NoAnswer);
        }
        if offset == total {
            return Ok(seen.into_iter().collect());
        }
    }
}

async fn purge(
    connection: &Connection,
    stream: &str,
    arguments: serde_json::Value,
) -> Result<(), Unavailable> {
    let status: stream::PurgeResponse =
        api(connection, format!("STREAM.PURGE.{stream}"), arguments)
            .await?
            .value()?;
    status.success.then_some(()).ok_or(Unavailable::NoAnswer)
}

impl Session for NatsSession<'_> {
    async fn publish(
        &mut self,
        box_id: &str,
        id: &str,
        bytes: &[u8],
    ) -> Result<Published, Unavailable> {
        let connection = self.connection()?;
        if box_id != self.box_id.as_str()
            || bytes.len() > wire::MAX_MESSAGE
            || id.is_empty()
            || id.trim() != id
        {
            return Err(Unavailable::NoAnswer);
        }
        let mut headers = HeaderMap::new();
        let id: async_nats::HeaderValue = id.parse().map_err(|_| Unavailable::NoAnswer)?;
        headers.insert(header::NATS_MESSAGE_ID, id);
        match publish(
            connection,
            HUB_MEMORY_BOX_STREAM,
            hub_memory_box_subject(self.box_id),
            headers,
            bytes,
            REQUEST,
        )
        .await?
        {
            Published::Conflict => Err(Unavailable::NoAnswer),
            answer => Ok(answer),
        }
    }

    async fn next(
        &mut self,
        box_id: &str,
        from: u64,
        restart: bool,
    ) -> Result<Option<Message>, Unavailable> {
        let connection = self.connection()?;
        if box_id != self.box_id.as_str() {
            return Err(Unavailable::NoAnswer);
        }
        crate::reader::next(connection, self.inbox, self.box_id, from, restart).await
    }

    async fn message(&mut self, number: u64) -> Result<Option<Message>, Unavailable> {
        let connection = self.connection()?;
        if number == 0 {
            return Err(Unavailable::NoAnswer);
        }
        get(connection, HUB_MEMORY_BOX_STREAM, json!({"seq": number}))
            .await?
            .map(|record| {
                if record.sequence != number {
                    return Err(Unavailable::NoAnswer);
                }
                message(
                    record.subject.as_str(),
                    record.sequence,
                    &record.headers,
                    &record.payload,
                )
            })
            .transpose()
    }

    async fn mailbox(&mut self) -> Result<Mailbox, Unavailable> {
        let info: stream::Info = api(
            self.connection()?,
            format!("STREAM.INFO.{HUB_MEMORY_BOX_STREAM}"),
            json!({}),
        )
        .await?
        .value()?;
        let last = info.state.last_sequence;
        Ok(Mailbox {
            created: info
                .created
                .unix_timestamp_nanos()
                .try_into()
                .map_err(|_| Unavailable::NoAnswer)?,
            first: if info.state.messages == 0 {
                last.checked_add(1).ok_or(Unavailable::NoAnswer)?
            } else {
                info.state.first_sequence
            },
            last,
            capacity: info
                .config
                .max_bytes
                .try_into()
                .map_err(|_| Unavailable::NoAnswer)?,
            bytes: info
                .state
                .bytes
                .try_into()
                .map_err(|_| Unavailable::NoAnswer)?,
        })
    }

    async fn purge_mailbox(&mut self, through: u64) -> Result<(), Unavailable> {
        let connection = self.connection()?;
        connection.require_witness().await?;
        // The filtered form deletes records without advancing the sequence
        // when the requested boundary is beyond the current tail.
        purge(
            connection,
            HUB_MEMORY_BOX_STREAM,
            json!({"filter": HUB_MEMORY_BOX_SUBJECT, "seq": through.checked_add(1).unwrap_or(0)}),
        )
        .await
    }

    async fn head(&mut self) -> Result<Option<StoredHead>, Unavailable> {
        file_message(self.connection()?, HUB_MEMORY_FILE_HEAD_SUBJECT).await
    }

    async fn replace_head(
        &mut self,
        expected: Option<u64>,
        bytes: &[u8],
    ) -> Result<Published, Unavailable> {
        let connection = self.connection()?;
        if bytes.len() > wire::MAX_PART {
            return Err(Unavailable::NoAnswer);
        }
        connection.require_witness().await?;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::NATS_EXPECTED_LAST_SUBJECT_SEQUENCE,
            expected.unwrap_or(0).to_string(),
        );
        publish(
            connection,
            HUB_MEMORY_FILE_STREAM,
            HUB_MEMORY_FILE_HEAD_SUBJECT.into(),
            headers,
            bytes,
            REQUEST,
        )
        .await
    }

    async fn file_space(&mut self) -> Result<FileSpace, Unavailable> {
        let info: stream::Info = api(
            self.connection()?,
            format!("STREAM.INFO.{HUB_MEMORY_FILE_STREAM}"),
            json!({}),
        )
        .await?
        .value()?;
        Ok(FileSpace {
            used: info
                .state
                .bytes
                .try_into()
                .map_err(|_| Unavailable::NoAnswer)?,
            capacity: info
                .config
                .max_bytes
                .try_into()
                .map_err(|_| Unavailable::NoAnswer)?,
        })
    }

    async fn upload(&mut self, name: &PartName, bytes: &[u8]) -> Result<Published, Unavailable> {
        let connection = self.connection()?;
        if bytes.len() > wire::MAX_PART {
            return Err(Unavailable::NoAnswer);
        }
        let subject = part_subject(name)?;
        connection
            .wait(&[], UPLOAD, async {
                let mut headers = HeaderMap::new();
                headers.insert(header::NATS_EXPECTED_LAST_SUBJECT_SEQUENCE, "0");
                let result = publish(
                    connection,
                    HUB_MEMORY_FILE_STREAM,
                    subject.clone(),
                    headers,
                    bytes,
                    UPLOAD,
                )
                .await?;
                if result != Published::Conflict {
                    return Ok(result);
                }
                // A retry can recover the original acknowledgement without ever
                // replacing the part. Don't identify different bytes as a retry.
                match file_message(connection, &subject).await? {
                    Some(part) if part.bytes == bytes => Ok(Published::Accepted(part.number)),
                    Some(_) => Ok(Published::Conflict),
                    None => Err(Unavailable::NoAnswer),
                }
            })
            .await
    }

    async fn part(&mut self, name: &PartName) -> Result<Option<Vec<u8>>, Unavailable> {
        Ok(file_message(self.connection()?, &part_subject(name)?)
            .await?
            .map(|record| record.bytes))
    }

    async fn list_parts(&mut self) -> Result<Vec<PartName>, Unavailable> {
        let connection = self.connection()?;
        connection.wait(&[], REQUEST, parts(connection)).await
    }

    async fn purge_part(&mut self, name: &PartName) -> Result<(), Unavailable> {
        let connection = self.connection()?;
        let subject = part_subject(name)?;
        connection.require_witness().await?;
        purge(
            connection,
            HUB_MEMORY_FILE_STREAM,
            json!({"filter": subject}),
        )
        .await
    }
}
