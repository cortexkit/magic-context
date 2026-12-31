//! Entorhinal owns project identities and decides which folders can have one.

use std::collections::BTreeSet;
use std::future::Future;

use cortexkit_role_compaction::wire::Refusal;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::client::{EntorhinalRefusal, RunnerClient};
use crate::transport::SubcRunnerClient;

#[derive(Debug, Deserialize)]
pub(super) struct Ensured {
    pub project_id: String,
    pub path: String,
    pub unmanaged: bool,
    pub created: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct Kept {
    pub project_id: String,
    pub reason: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct Removed {
    pub removed: Vec<String>,
    pub kept: Vec<Kept>,
}

impl Removed {
    pub fn check(&self, requested: &[String]) -> Result<(), Refusal> {
        let reported: BTreeSet<_> = self
            .removed
            .iter()
            .chain(self.kept.iter().map(|kept| &kept.project_id))
            .collect();
        if reported.len() != self.removed.len() + self.kept.len()
            || reported != requested.iter().collect()
        {
            return Err(Refusal::new(
                "project_unavailable",
                "The project service did not report every folder.",
                None,
            ));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
pub(super) trait Unmanaged: Send + Sync {
    #[cfg(test)]
    fn trust_listed_folders(&self) -> bool {
        false
    }

    #[cfg(test)]
    fn before_project_checkpoint(&self) -> Result<(), Refusal> {
        Ok(())
    }

    async fn ensure(&self, path: &str) -> Result<Ensured, Refusal>;
    async fn remove(&self, projects: &[String]) -> Result<Removed, Refusal>;
}

type CatalogReply = Option<Result<Vec<u8>, EntorhinalRefusal>>;

enum CallError {
    Malformed(serde_json::Error),
    Refused(EntorhinalRefusal),
    Unavailable,
}

impl From<CallError> for Refusal {
    fn from(error: CallError) -> Self {
        match error {
            CallError::Malformed(error) => super::internal(error),
            // Its own words name a method, which tells a person nothing.
            CallError::Refused(error) if error.code == "unknown_method" => Refusal::new(
                "part_too_old",
                "Fonsos and Projects is too old for this move. Run `ck upgrade`, then try again.",
                Some(json!({"part": "entorhinal"})),
            ),
            CallError::Refused(error) => Refusal::new(&error.code, &error.message, error.detail),
            CallError::Unavailable => Refusal::new(
                "not_ready",
                "The project service is not available yet.",
                None,
            ),
        }
    }
}

async fn call<T: serde::de::DeserializeOwned, F: Future<Output = CatalogReply>>(
    send: impl FnOnce(Vec<u8>) -> F,
    method: &str,
    params: Value,
) -> Result<T, CallError> {
    #[derive(Deserialize)]
    struct Reply<T> {
        result: T,
    }
    let bytes = serde_json::to_vec(&json!({"method": method, "params": params}))
        .map_err(CallError::Malformed)?;
    match send(bytes).await {
        Some(Ok(bytes)) => serde_json::from_slice::<Reply<T>>(&bytes)
            .map(|reply| reply.result)
            .map_err(CallError::Malformed),
        Some(Err(error)) => Err(CallError::Refused(error)),
        None => Err(CallError::Unavailable),
    }
}

pub(super) async fn ensure<F: Future<Output = CatalogReply>>(
    path: &str,
    send: impl FnOnce(Vec<u8>) -> F,
) -> Result<Ensured, Refusal> {
    Ok(call(send, "project.ensure_unmanaged", json!({"path": path})).await?)
}

pub(super) async fn remove<F: Future<Output = CatalogReply>>(
    projects: &[String],
    send: impl FnOnce(Vec<u8>) -> F,
) -> Result<Removed, Refusal> {
    Ok(call(
        send,
        "project.remove_unmanaged",
        json!({"project_ids": projects}),
    )
    .await?)
}

pub(crate) enum UnmanagedRoot {
    Unmanaged(String),
    NotUnmanaged,
    Unknown,
}

pub(crate) async fn lookup_root(client: &impl RunnerClient, project: &str) -> UnmanagedRoot {
    #[derive(Deserialize)]
    struct Root {
        project_id: String,
        unmanaged: bool,
        root: Option<String>,
    }
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        call::<Root, _>(
            |body| client.catalog_call(body),
            "project.unmanaged_root",
            json!({"project_id": project}),
        ),
    )
    .await;
    match reply {
        Ok(Ok(reply)) if reply.project_id == project => match (reply.unmanaged, reply.root) {
            (true, Some(root)) if !root.is_empty() => UnmanagedRoot::Unmanaged(root),
            (false, _) => UnmanagedRoot::NotUnmanaged,
            _ => UnmanagedRoot::Unknown,
        },
        Ok(Err(CallError::Refused(error))) if error.code == "unknown_method" => {
            UnmanagedRoot::NotUnmanaged
        }
        _ => UnmanagedRoot::Unknown,
    }
}

#[async_trait::async_trait]
impl Unmanaged for SubcRunnerClient {
    async fn ensure(&self, path: &str) -> Result<Ensured, Refusal> {
        ensure(path, |body| self.catalog_call(body)).await
    }

    async fn remove(&self, projects: &[String]) -> Result<Removed, Refusal> {
        remove(projects, |body| self.catalog_call(body)).await
    }
}
