//! Read Entorhinal's committed project-removal receipts under ck-mc's own identity.

use std::collections::HashSet;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};

use super::Scope;
use crate::client::RunnerClient;

pub(crate) const MARKER: &str = "project.removal";
const ONE: &str = "project.removal_receipt";
const LIST: &str = "project.removal_receipts";
const DEADLINE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    pub(crate) removal_id: String,
    pub(crate) project_id: String,
    pub(crate) removed_at_ms: i64,
    pub(crate) owners: Vec<Owner>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Owner {
    pub(crate) computer: String,
    pub(crate) module: String,
    pub(crate) scope: Scope,
    pub(crate) review_digest: String,
    pub(crate) selected: Vec<String>,
    #[serde(default, deserialize_with = "shared_with")]
    pub(crate) shared_with: Option<Vec<String>>,
}

fn shared_with<'de, D: Deserializer<'de>>(data: D) -> Result<Option<Vec<String>>, D::Error> {
    Vec::deserialize(data).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply<T> {
    result: T,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Listing {
    receipts: Vec<Receipt>,
}

pub(crate) fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl Receipt {
    fn validate(&self) -> Result<(), &'static str> {
        if !hex(&self.removal_id, 32)
            || self
                .project_id
                .strip_prefix("pj-")
                .is_none_or(str::is_empty)
            || !self.project_id.bytes().all(|byte| byte.is_ascii_graphic())
            || self.owners.len() > 32
        {
            return Err("invalid removal receipt identity or owner count");
        }
        let mut previous = None;
        let mut all_computers = HashSet::new();
        for owner in &self.owners {
            owner.validate()?;
            let shared = owner.scope == Scope::AllComputers;
            let key = (owner.computer.as_str(), owner.module.as_str(), !shared);
            if previous.is_some_and(|earlier| earlier >= key)
                || (shared && !all_computers.insert(owner.module.as_str()))
            {
                return Err("duplicate or unsorted removal receipt owners");
            }
            previous = Some(key);
        }
        Ok(())
    }
}

impl Owner {
    fn validate(&self) -> Result<(), &'static str> {
        let roster_matches = match (self.scope, self.shared_with.as_deref()) {
            (Scope::ThisComputer, None) => true,
            (Scope::AllComputers, Some(roster)) => {
                roster.first() == Some(&self.computer)
                    && roster.len() <= 32
                    && roster.iter().all(|id| hex(id, 32))
                    && roster.windows(2).all(|pair| pair[0] < pair[1])
            }
            _ => false,
        };
        let mut selected = HashSet::new();
        if !roster_matches
            || !hex(&self.computer, 32)
            || !hex(&self.review_digest, 64)
            || self.module.is_empty()
            || self.selected.len() > 64
            || !self
                .selected
                .iter()
                .all(|group| (1..=128).contains(&group.len()) && selected.insert(group.as_str()))
        {
            return Err("invalid removal receipt owner");
        }
        Ok(())
    }
}

fn decode_one(bytes: &[u8], removal: &str) -> Result<Option<Receipt>, &'static str> {
    let reply: Reply<serde_json::Value> =
        serde_json::from_slice(bytes).map_err(|_| "invalid removal receipt reply")?;
    if reply.result.is_null() {
        return Ok(None);
    }
    let receipt: Receipt =
        serde_json::from_value(reply.result).map_err(|_| "invalid removal receipt")?;
    receipt.validate()?;
    if removal != receipt.removal_id {
        return Err("the removal receipt names a different removal");
    }
    Ok(Some(receipt))
}

fn decode_list(bytes: &[u8], project: Option<&str>) -> Result<Vec<Receipt>, &'static str> {
    let Reply { result } = serde_json::from_slice::<Reply<Listing>>(bytes)
        .map_err(|_| "invalid removal receipt listing")?;
    let mut ids = HashSet::new();
    for receipt in &result.receipts {
        receipt.validate()?;
        if project.is_some_and(|project| project != receipt.project_id)
            || !ids.insert(receipt.removal_id.as_str())
        {
            return Err("unexpected removal receipt in listing");
        }
    }
    Ok(result.receipts)
}

async fn call(
    client: &impl RunnerClient,
    method: &str,
    params: impl Serialize,
) -> Result<Vec<u8>, &'static str> {
    let request = cortexkit_agent_identity::Request::new(method, params);
    let bytes = serde_json::to_vec(&request).expect("receipt requests serialize");
    let identity = crate::agent_data::resolve::lookup_identity();
    match tokio::time::timeout(DEADLINE, client.entorhinal_call(&identity, bytes)).await {
        Ok(Some(Ok(bytes))) => Ok(bytes),
        Ok(Some(Err(_))) => Err("Entorhinal refused the removal receipt read"),
        _ => Err("Entorhinal did not answer the removal receipt read"),
    }
}

pub(crate) async fn read_one(
    client: &impl RunnerClient,
    removal: &str,
) -> Result<Option<Receipt>, &'static str> {
    if !hex(removal, 32) {
        return Ok(None);
    }
    let answer = call(client, ONE, serde_json::json!({"removal_id": removal})).await;
    let receipt = match answer {
        Ok(bytes) => decode_one(&bytes, removal)?,
        Err(_) => read_list(client, None)
            .await?
            .into_iter()
            .find(|receipt| receipt.removal_id == removal),
    };
    if let Some(receipt) = &receipt {
        check_reserved(receipt)?;
    }
    Ok(receipt)
}

pub(crate) async fn read_list(
    client: &impl RunnerClient,
    project: Option<&str>,
) -> Result<Vec<Receipt>, &'static str> {
    let params = project.map_or_else(
        || serde_json::json!({}),
        |id| serde_json::json!({"project_id": id}),
    );
    let bytes = call(client, LIST, params).await?;
    let receipts = decode_list(&bytes, project)?;
    for receipt in &receipts {
        check_reserved(receipt)?;
    }
    Ok(receipts)
}

fn check_reserved(receipt: &Receipt) -> Result<(), &'static str> {
    if receipt
        .owners
        .iter()
        .any(|owner| owner.module != crate::MODULE_ID)
    {
        return Err("a module-scoped removal receipt names another module");
    }
    Ok(())
}

#[cfg(test)]
#[path = "receipt_tests.rs"]
mod tests;
