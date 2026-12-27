//! Which reranker to use, as selected by the user and project settings.

use serde_json::Value;

use crate::synapse_catalog::{module_id, SYNAPSE_MODULE};

/// The most candidates one rerank scores.
pub(crate) const POOL: usize = 20;

/// Which reranker an explicit search uses (`rerank.*`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reranker {
    Off,
    /// A Synapse module over subc, by its module id: [`SYNAPSE_MODULE`]
    /// unless the user's `rerank.module` names another.
    Synapse(String),
    /// A hosted `/rerank` endpoint; user configuration only.
    Remote(Remote),
}

impl Default for Reranker {
    fn default() -> Self {
        Self::local_synapse()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Remote {
    /// The API base; a `tei+` prefix selects the Hugging Face TEI shape.
    pub endpoint: Option<String>,
    pub model: Option<String>,
    /// The user's text, or a vault credential the user's file names as
    /// `{vault:<credential id>}`.
    pub api_key: Option<crate::vault::ApiKey>,
    /// Clamped to 50..=15000 ms; default 1500.
    pub timeout_ms: u64,
    /// The most candidates sent, 1..=20; default 20.
    pub top_n: usize,
    pub(crate) spend: crate::spend::Context,
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Remote")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

pub(crate) fn remote_selected(rerank: &Value) -> bool {
    rerank["provider"].as_str() == Some("remote")
}

impl Reranker {
    /// The local Synapse module, the default reranker.
    pub fn local_synapse() -> Self {
        Self::Synapse(SYNAPSE_MODULE.to_owned())
    }

    /// The reranker from the configuration tiers. Only the user picks a
    /// reranker or where text is sent, the Synapse module included; a
    /// project may only switch it off.
    /// A `{vault:}` key here is never read (no vault); the configuration
    /// loader resolves settings with [`Reranker::from_tiers_in`].
    pub fn from_tiers(user: &Value, project: &Value) -> Self {
        Self::from_tiers_in(user, project, &crate::vault::Vault::none())
    }

    /// [`Reranker::from_tiers`], reading a `{vault:}` key from `vault`.
    pub(crate) fn from_tiers_in(
        user: &Value,
        project: &Value,
        vault: &crate::vault::Vault,
    ) -> Self {
        Self::from_layers_in(user, &[project], vault)
    }

    pub(crate) fn from_layers_in(
        user: &Value,
        overlays: &[&Value],
        vault: &crate::vault::Vault,
    ) -> Self {
        if overlays
            .iter()
            .any(|layer| layer.pointer("/rerank/provider").and_then(Value::as_str) == Some("off"))
        {
            return Self::Off;
        }
        let rerank = &user["rerank"];
        match rerank["provider"].as_str() {
            Some("off") => Self::Off,
            _ if remote_selected(rerank) => Self::Remote(Remote {
                endpoint: text(rerank, "endpoint"),
                model: text(rerank, "model"),
                api_key: rerank["api_key"]
                    .as_str()
                    .filter(|key| !key.is_empty())
                    .map(|key| crate::config::user_secret(key, vault)),
                timeout_ms: rerank["timeout_ms"]
                    .as_f64()
                    .filter(|ms| ms.is_finite() && ms.fract() == 0.0)
                    .map_or(1500, |ms| ms.clamp(50.0, 15_000.0) as u64),
                top_n: crate::config::integer(&rerank["top_n"])
                    .filter(|n| (1..=20).contains(n))
                    .map_or(POOL, |n| n as usize),
                spend: Default::default(),
            }),
            _ => Self::Synapse(
                rerank["module"]
                    .as_str()
                    .and_then(module_id)
                    .unwrap_or(SYNAPSE_MODULE)
                    .to_owned(),
            ),
        }
    }

    /// The pool size this reranker scores.
    pub fn pool(&self) -> usize {
        match self {
            Self::Remote(remote) => remote.top_n,
            _ => POOL,
        }
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    value[key]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}
