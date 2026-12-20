//! Read-only pages for display calls. The transport must authenticate the
//! display caller before entering this service; a call reference is not a grant.

mod request;
mod scope;
#[cfg(test)]
mod tests;

use std::{io, path::Path, sync::Arc, time::Duration};

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use tokio::sync::OwnedSemaphorePermit;

use crate::memory_writes::{get_agent_memory, Writer};
use crate::tool_views::read::{MemoryFacts, NoteFacts, Read, ReadError, ReadItem, ReadReply};

pub(crate) use request::Request;
pub(crate) use scope::Lead;
use scope::Verified;

pub(crate) const MAX_KEYS: usize = 64;
pub(crate) const DEADLINE: Duration = Duration::from_secs(3);
const MAX_REPLY: usize = 256 * 1024;

pub(crate) fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::ZERO)?;
    let deadline = std::time::Instant::now() + DEADLINE;
    conn.progress_handler(1_000, Some(move || std::time::Instant::now() >= deadline))?;
    Ok(conn)
}

pub(crate) async fn on_disk<T: Send + 'static>(
    permit: &Arc<OwnedSemaphorePermit>,
    read: impl FnOnce() -> rusqlite::Result<T> + Send + 'static,
) -> Result<T, ReadError> {
    // Keep the slot even if an outer timeout stops waiting for SQLite.
    let permit = permit.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        read()
    })
    .await
    .map_err(|_| ReadError::ScopeUnavailable)?
    .map_err(|_| ReadError::ScopeUnavailable)
}

pub(crate) async fn current_scope<C: crate::client::RunnerClient + Send + Sync + 'static>(
    client: &Arc<C>,
    packs: &Arc<crate::memory_profile::Loader>,
    key: &SessionRef,
    lead: &Lead,
    config: &crate::config::Config,
    read: Read,
) -> Result<Verified, ReadError> {
    lead.verify(client, packs, key, config, read)
        .await
        .ok_or(ReadError::ScopeUnavailable)
}

pub(crate) fn items(
    path: &Path,
    read: Read,
    key: &SessionRef,
    verified: &Verified,
    ids: Vec<(String, i64)>,
) -> rusqlite::Result<Result<Vec<u8>, ReadError>> {
    let mut conn = open_read_only(path)?;
    let tx = conn.transaction()?;
    match read {
        Read::Memories => {
            crate::memory_profile::visibility::install_sql(&tx)?;
            let who = Writer {
                harness: &key.harness,
                session: &key.session,
                project: verified.project(),
                authority: Some(&verified.authority),
                line: None,
            };
            collect(ids, |id| {
                Ok(get_agent_memory(&tx, id, &verified.reader)?
                    .filter(|memory| who.owns(memory))
                    .map(|memory| {
                        (
                            memory.content,
                            MemoryFacts {
                                category: Some(memory.category_id),
                                level: Some(memory.level),
                            },
                        )
                    }))
            })
        }
        Read::Notes => collect(ids, |id| {
            Ok(
                crate::context_db::view_session_note(&tx, key, id)?.map(|note| {
                    (
                        note.content,
                        NoteFacts {
                            status: Some(note.status),
                        },
                    )
                }),
            )
        }),
    }
}

fn collect<F: Serialize>(
    ids: Vec<(String, i64)>,
    mut load: impl FnMut(i64) -> rusqlite::Result<Option<(String, F)>>,
) -> rusqlite::Result<Result<Vec<u8>, ReadError>> {
    let mut bytes = 0;
    let mut items = Vec::with_capacity(ids.len());
    for (id, number) in ids {
        items.push(match load(number)? {
            Some((text, facts)) => {
                bytes += text.len();
                if bytes >= MAX_REPLY {
                    return Ok(Err(ReadError::TooLarge));
                }
                ReadItem::Found { id, text, facts }
            }
            None => ReadItem::Missing { id },
        });
    }
    let mut body = ReplyBytes(Vec::new());
    Ok(serde_json::to_writer(&mut body, &ReadReply { items })
        .map(|()| body.0)
        .map_err(|_| ReadError::TooLarge))
}

struct ReplyBytes(Vec<u8>);

impl io::Write for ReplyBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() >= MAX_REPLY - self.0.len() {
            return Err(io::Error::other("view reply too large"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
