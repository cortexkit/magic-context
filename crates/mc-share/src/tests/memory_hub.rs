use std::collections::{BTreeMap, VecDeque};

use crate::{
    hub::{
        FileSpace, Hub, Mailbox, Message, PartName, Published, Session, SessionId, StoredHead,
        Unavailable,
    },
    wire,
};

#[derive(Clone)]
pub(super) struct MailboxImage {
    pub(super) messages: BTreeMap<u64, Message>,
    pub(super) created: u64,
    last: u64,
    dedup: BTreeMap<String, (u64, u64)>,
    readers: BTreeMap<String, u64>,
}

#[derive(Clone, Default)]
pub(super) struct FileImage {
    pub(super) parts: BTreeMap<PartName, (u64, Vec<u8>)>,
    pub(super) head: Option<StoredHead>,
    last: u64,
}

#[derive(Clone, Copy)]
pub(super) enum Answer {
    Lost,
    RefuseToAnswer,
}

#[derive(Clone, Debug)]
pub(super) enum Accepted {
    Message(Message),
    Head(StoredHead),
}

#[derive(Clone)]
pub(super) struct MemoryHub {
    pub(super) mailbox: MailboxImage,
    pub(super) files: FileImage,
    pub(super) box_capacity: usize,
    pub(super) file_capacity: usize,
    pub(super) now: u64,
    pub(super) publish_answers: VecDeque<Answer>,
    pub(super) cas_answers: VecDeque<Answer>,
    pub(super) accepted: Vec<Accepted>,
    pub(super) operations: u64,
    pub(super) observe: Option<fn(&Self)>,
    pub(super) pause_after: Option<u64>,
    pub(super) after_head: Option<fn(&mut Self)>,
    pub(super) before_publish: Option<fn(&mut Self)>,
    pub(super) after_file_space: Option<fn(&mut Self)>,
    incarnation: u64,
}

impl MemoryHub {
    pub(super) fn new(created: u64, box_capacity: usize, file_capacity: usize) -> Self {
        Self {
            mailbox: MailboxImage {
                messages: BTreeMap::new(),
                created,
                last: 0,
                dedup: BTreeMap::new(),
                readers: BTreeMap::new(),
            },
            files: FileImage::default(),
            box_capacity,
            file_capacity,
            now: 0,
            publish_answers: VecDeque::new(),
            cas_answers: VecDeque::new(),
            accepted: Vec::new(),
            operations: 0,
            observe: None,
            pause_after: None,
            after_head: None,
            before_publish: None,
            after_file_space: None,
            incarnation: 0,
        }
    }

    pub(super) fn restore_mailbox(&mut self, image: MailboxImage) {
        self.disconnect();
        self.mailbox = image;
        self.mailbox.readers.clear();
    }

    pub(super) fn restore_files(&mut self, image: FileImage) {
        self.disconnect();
        self.files = image;
    }

    pub(super) fn disconnect(&mut self) {
        self.incarnation += 1;
    }

    async fn result<T>(&mut self, value: T, answer: Option<Answer>) -> Result<T, Unavailable> {
        self.operations += 1;
        if let Some(observe) = self.observe {
            observe(self);
        }
        if self.pause_after == Some(self.operations) {
            self.pause_after = None;
            // The test can drop the suspended turn after the hub acted but
            // before the replica had any chance to use the response.
            std::future::pending::<()>().await;
        }
        if answer.is_some() {
            Err(Unavailable::NoAnswer)
        } else {
            Ok(value)
        }
    }

    fn file_bytes(&self) -> usize {
        self.files
            .parts
            .values()
            .map(|(_, bytes)| bytes.len())
            .sum::<usize>()
            + self.files.head.as_ref().map_or(0, |head| head.bytes.len())
    }

    fn box_bytes(&self) -> usize {
        self.mailbox
            .messages
            .values()
            .map(|message| message.bytes.len())
            .sum()
    }
}

impl Session for MemoryHub {
    async fn publish(
        &mut self,
        _box_id: &str,
        id: &str,
        bytes: &[u8],
    ) -> Result<Published, Unavailable> {
        let answer = self.publish_answers.pop_front();
        if let Some(before_publish) = self.before_publish.take() {
            before_publish(self);
        }
        if matches!(answer, Some(Answer::RefuseToAnswer)) {
            return self.result(Published::Conflict, answer).await;
        }
        if let Some((number, when)) = self.mailbox.dedup.get(id).copied() {
            if self.now.saturating_sub(when) < 120_000 {
                return self.result(Published::Accepted(number), answer).await;
            }
        }
        if bytes.len() > wire::MAX_MESSAGE || self.box_bytes() + bytes.len() > self.box_capacity {
            return self.result(Published::Full, answer).await;
        }
        self.mailbox.last += 1;
        let number = self.mailbox.last;
        let message = Message {
            number,
            id: id.into(),
            bytes: bytes.to_vec(),
        };
        self.mailbox.messages.insert(number, message.clone());
        self.mailbox.dedup.insert(id.into(), (number, self.now));
        self.accepted.push(Accepted::Message(message));
        self.result(Published::Accepted(number), answer).await
    }

    async fn next(
        &mut self,
        box_id: &str,
        from: u64,
        restart: bool,
    ) -> Result<Option<Message>, Unavailable> {
        let cursor = self
            .mailbox
            .readers
            .entry(box_id.to_owned())
            .or_insert(from);
        if restart {
            *cursor = from;
        }
        let result = self
            .mailbox
            .messages
            .range(*cursor..)
            .next()
            .map(|(_, msg)| msg.clone());
        if let Some(msg) = &result {
            *cursor = msg.number + 1;
        }
        self.result(result, None).await
    }

    async fn message(&mut self, number: u64) -> Result<Option<Message>, Unavailable> {
        self.result(self.mailbox.messages.get(&number).cloned(), None)
            .await
    }

    async fn mailbox(&mut self, covered: u64, retain_bytes: usize) -> Result<Mailbox, Unavailable> {
        let mut retained = 0;
        let mut trim_through = 0;
        for (&number, message) in self.mailbox.messages.range(..=covered).rev() {
            if retained >= retain_bytes {
                trim_through = number;
                break;
            }
            retained += message.bytes.len();
        }
        let suffix = self.mailbox.messages.range(covered.saturating_add(1)..);
        self.result(
            Mailbox {
                created: self.mailbox.created,
                first: self
                    .mailbox
                    .messages
                    .keys()
                    .next()
                    .copied()
                    .unwrap_or(self.mailbox.last + 1),
                last: self.mailbox.last,
                capacity: self.box_capacity,
                suffix_bytes: suffix.clone().map(|(_, msg)| msg.bytes.len()).sum(),
                suffix_key: suffix
                    .filter_map(|(_, msg)| {
                        wire::header(&msg.bytes).ok().map(|header| header.key_epoch)
                    })
                    .min(),
                trim_through,
            },
            None,
        )
        .await
    }

    async fn purge_mailbox(&mut self, through: u64) -> Result<(), Unavailable> {
        self.mailbox.messages.retain(|number, _| *number > through);
        self.result((), None).await
    }

    async fn head(&mut self) -> Result<Option<StoredHead>, Unavailable> {
        self.result(self.files.head.clone(), None).await
    }

    async fn replace_head(
        &mut self,
        expected: Option<u64>,
        bytes: &[u8],
    ) -> Result<Published, Unavailable> {
        let answer = self.cas_answers.pop_front();
        if matches!(answer, Some(Answer::RefuseToAnswer)) {
            return self.result(Published::Conflict, answer).await;
        }
        if self.files.head.as_ref().map(|head| head.number) != expected {
            return self.result(Published::Conflict, answer).await;
        }
        let replaced = self.files.head.as_ref().map_or(0, |head| head.bytes.len());
        if bytes.len() > wire::MAX_PART
            || self.file_bytes() - replaced + bytes.len() > self.file_capacity
        {
            return self.result(Published::Full, answer).await;
        }
        self.files.last += 1;
        let head = StoredHead {
            number: self.files.last,
            bytes: bytes.to_vec(),
        };
        self.accepted.push(Accepted::Head(head.clone()));
        self.files.head = Some(head);
        let accepted = self.files.last;
        if let Some(after_head) = self.after_head.take() {
            after_head(self);
        }
        self.result(Published::Accepted(accepted), answer).await
    }

    async fn upload(&mut self, name: &PartName, bytes: &[u8]) -> Result<Published, Unavailable> {
        if let Some((number, previous)) = self.files.parts.get(name) {
            let result = if previous == bytes {
                Published::Accepted(*number)
            } else {
                Published::Conflict
            };
            return self.result(result, None).await;
        }
        if bytes.len() > wire::MAX_PART || self.file_bytes() + bytes.len() > self.file_capacity {
            return self.result(Published::Full, None).await;
        }
        self.files.last += 1;
        self.files
            .parts
            .insert(name.clone(), (self.files.last, bytes.to_vec()));
        self.result(Published::Accepted(self.files.last), None)
            .await
    }

    async fn file_space(&mut self) -> Result<FileSpace, Unavailable> {
        let snapshot = FileSpace {
            capacity: self.file_capacity,
            used: self.file_bytes(),
        };
        if let Some(after_file_space) = self.after_file_space.take() {
            after_file_space(self);
        }
        self.result(snapshot, None).await
    }

    async fn part(&mut self, name: &PartName) -> Result<Option<Vec<u8>>, Unavailable> {
        self.result(
            self.files.parts.get(name).map(|(_, bytes)| bytes.clone()),
            None,
        )
        .await
    }

    async fn list_parts(&mut self) -> Result<Vec<PartName>, Unavailable> {
        self.result(self.files.parts.keys().cloned().collect(), None)
            .await
    }

    async fn purge_part(&mut self, name: &PartName) -> Result<(), Unavailable> {
        self.files.parts.remove(name);
        self.result((), None).await
    }
}

pub(super) struct Bound<'a> {
    hub: &'a mut MemoryHub,
    id: SessionId,
}

impl Hub for MemoryHub {
    type Connection<'a> = Bound<'a>;

    async fn connect(&mut self) -> Result<SessionId, Unavailable> {
        self.result(SessionId(self.incarnation), None).await
    }

    fn session(&mut self, id: SessionId) -> Self::Connection<'_> {
        Bound { hub: self, id }
    }
}

macro_rules! request {
    ($method:ident($($arg:ident: $arg_type:ty),*) -> $result:ty) => {
        async fn $method(&mut self, $($arg: $arg_type),*) -> Result<$result, Unavailable> {
            if self.id != SessionId(self.hub.incarnation) {
                return Err(Unavailable::SessionOver);
            }
            self.hub.$method($($arg),*).await
        }
    };
}

impl Session for Bound<'_> {
    request!(publish(box_id: &str, id: &str, bytes: &[u8]) -> Published);
    request!(next(box_id: &str, from: u64, restart: bool) -> Option<Message>);
    request!(message(number: u64) -> Option<Message>);
    request!(mailbox(covered: u64, retain_bytes: usize) -> Mailbox);
    request!(purge_mailbox(through: u64) -> ());
    request!(head() -> Option<StoredHead>);
    request!(replace_head(expected: Option<u64>, bytes: &[u8]) -> Published);
    request!(upload(name: &PartName, bytes: &[u8]) -> Published);
    request!(file_space() -> FileSpace);
    request!(part(name: &PartName) -> Option<Vec<u8>>);
    request!(list_parts() -> Vec<PartName>);
    request!(purge_part(name: &PartName) -> ());
}
