use std::ffi::OsString;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use cortexkit_restore::answer::{Answer, AnswerResult, HereNow};
use cortexkit_restore::call::{Call, CallError};
use cortexkit_restore::run::{HereReply, HereRequest};
use cortexkit_restore::What;
use cortexkit_role_compaction::wire::{self, Refusal};

use crate::store::read_unsigned;

use super::{keep::source, read_only};

pub fn cli(args: &[OsString]) -> Result<ExitCode, Box<dyn std::error::Error + Send + Sync>> {
    write_cli(args, io::stdout().lock(), io::stderr().lock(), || {
        match crate::storage_paths::context_db_path() {
            Ok(context) => {
                let sessions = crate::storage_paths::store_path(&context);
                rows(Ok(&context), sessions.as_deref().map_err(|_| ()))
            }
            Err(_) => rows(Err(()), Err(())),
        }
    })
}

pub(super) fn write_cli(
    args: &[OsString],
    mut out: impl Write,
    err: impl Write,
    inventory: impl FnOnce() -> Vec<HereNow>,
) -> Result<ExitCode, Box<dyn std::error::Error + Send + Sync>> {
    let call = Call::parse(args.iter().cloned()).and_then(|call| {
        call.is_here().then_some(call).ok_or_else(|| {
            CallError::new(
                "CortexKit places and takes back this module's files; only --here is supported",
            )
        })
    });
    if let Err(error) = call {
        error.write_report(err)?;
        return Ok(ExitCode::from(error.exit_code() as u8));
    }
    // Both starts and this inventory resolve the same store paths. No run
    // lookup is needed: there is no deletion to authorize and no ID to name.
    let mut answer = Answer::new(AnswerResult::Nothing, "Nothing will be deleted for good.");
    answer.here_now = inventory();
    Ok(ExitCode::from(answer.write_to(&mut out)? as u8))
}

pub(super) fn rows(context: Result<&Path, ()>, sessions: Result<&Path, ()>) -> Vec<HereNow> {
    let mut rows = Vec::new();
    match context.and_then(|path| {
        read_only::read(path, |conn| {
            let tx = conn.unchecked_transaction()?;
            source::check_readable(&tx, source::Kind::Context, None)
                .map_err(rusqlite::Error::ToSqlConversionFailure)?;
            tx.query_row(
                "SELECT (SELECT COUNT(*) FROM memories), (SELECT COUNT(*) FROM notes)",
                [],
                |row| Ok((read_unsigned(row, 0)?, read_unsigned(row, 1)?)),
            )
        })
        .map_err(|_| ())
    }) {
        Ok(counts) => {
            let (memories, notes) = counts.unwrap_or_default();
            rows.extend([
                HereNow::counted(What::MEMORIES, memories),
                HereNow::counted(What::NOTES, notes),
            ]);
        }
        Err(()) => rows.push(HereNow::unreadable_store()),
    }
    match sessions.and_then(|path| {
        read_only::read(path, |conn| {
            let tx = conn.unchecked_transaction()?;
            source::check_readable(&tx, source::Kind::Sessions, None)
                .map_err(rusqlite::Error::ToSqlConversionFailure)?;
            tx.query_row("SELECT COUNT(*) FROM sessions", [], |row| {
                read_unsigned(row, 0)
            })
        })
        .map_err(|_| ())
    }) {
        Ok(count) => rows.push(HereNow::counted(What::CHATS, count.unwrap_or_default())),
        Err(()) => rows.push(HereNow::unreadable_store()),
    }
    rows
}

pub(crate) async fn query(
    paths: Option<(std::path::PathBuf, std::path::PathBuf)>,
    body: &[u8],
) -> Result<Vec<u8>, Refusal> {
    let (_, params) = wire::decode(body)?;
    let _: HereRequest = wire::params(params)?;
    let rows = tokio::task::spawn_blocking(move || match paths {
        Some((context, sessions)) => rows(Ok(&context), Ok(&sessions)),
        None => [What::MEMORIES, What::NOTES, What::CHATS]
            .into_iter()
            .map(|what| HereNow::counted(what, 0))
            .collect(),
    })
    .await
    .map_err(|_| {
        Refusal::new(
            "internal_error",
            "The restore inventory did not finish.",
            None,
        )
    })?;
    Ok(serde_json::to_vec(&HereReply::rows(rows)).expect("the inventory serializes"))
}
