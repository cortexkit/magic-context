//! Admission for metered retrieval, before any text goes to its provider.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cortexkit_role_budget::{self as wire, CardPolicy, Kind, ReplyDecodeError, Verdict};
use serde_json::Value;
use tokio::time::Instant;

use super::{catalog::Catalog, Report, PUSH_TIMEOUT, RETRY_FIRST, RETRY_MAX};

const VERDICT_TIMEOUT: Duration = Duration::from_millis(300);

pub(crate) const SKIPPED: &str = "spending_limit";
pub(crate) const NOTICE: &str =
    "Matched by words only: meaning search was skipped because of the project's spending limit.";

pub(crate) enum Retrieval<'a> {
    Embedding {
        inputs: &'a [String],
        background: bool,
    },
    Rerank {
        query: &'a str,
        documents: &'a [String],
    },
}

impl Retrieval<'_> {
    fn kind(&self) -> Kind {
        match self {
            Self::Embedding { .. } => Kind::Embedding,
            Self::Rerank { .. } => Kind::Search,
        }
    }

    fn background(&self) -> bool {
        matches!(
            self,
            Self::Embedding {
                background: true,
                ..
            }
        )
    }

    fn estimated_input_tokens(&self) -> u64 {
        let tokens = |text: &str| crate::tokens::bytes(text.len() as u64);
        let (texts, extra) = match *self {
            Self::Embedding { inputs, .. } => (inputs, 0),
            Self::Rerank { query, documents } => (documents, tokens(query)),
        };
        texts
            .iter()
            .fold(extra, |total, text| total.saturating_add(tokens(text)))
            .max(1)
    }
}

#[async_trait::async_trait]
pub(crate) trait Route: Send + Sync + 'static {
    async fn call(&self, body: Vec<u8>, timeout: Duration) -> Result<Vec<u8>, RouteFailure>;
}

pub(crate) enum RouteFailure {
    NotInstalled,
    TooOld(TooOld),
    Unavailable,
}

/// What a Spending Tracker older than this module can't read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TooOld {
    /// `card: "never"`.
    Card,
    /// A request without `est_cost_nanos`.
    NoEstimate,
}

pub(crate) fn too_old(code: &str, detail: Option<&Value>) -> Option<TooOld> {
    if code != wire::MALFORMED {
        return None;
    }
    match detail?["field"].as_str()? {
        "card" => Some(TooOld::Card),
        "est_cost_nanos" => Some(TooOld::NoEstimate),
        _ => None,
    }
}

pub(crate) fn decode(bytes: &[u8]) -> Result<Verdict, ReplyDecodeError> {
    wire::decode_verdict_reply_with_approval(bytes).map(|reply| reply.verdict)
}

fn log_verdict(request_id: &str, verdict: &Verdict) {
    let (decision, hold_id) = match verdict {
        Verdict::Allow { hold_id, .. } => ("allow", hold_id.as_deref()),
        Verdict::Refuse { .. } => ("refuse", None),
        Verdict::Pending { .. } => ("pending", None),
        Verdict::Ask { .. } => ("ask", None),
        Verdict::Declined { .. } => ("declined", None),
        _ => ("unknown", None),
    };
    tracing::debug!(
        request_id,
        decision,
        hold_id,
        "ck-mc: Spending Tracker verdict"
    );
}

pub(super) struct Budget {
    route: Arc<dyn Route>,
    card_logged: AtomicBool,
    no_estimate_logged: AtomicBool,
    background: Mutex<HashMap<Option<String>, Backoff>>,
}

impl std::fmt::Debug for Budget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Budget").finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Blocked {
    Refused,
    Unavailable,
}

struct Backoff {
    until: Instant,
    delay: Duration,
    state: Blocked,
}

pub(super) struct Allow {
    pub(super) request_id: String,
    pub(super) hold: Option<Hold>,
}

impl Budget {
    pub(super) fn new(route: impl Route) -> Self {
        Self {
            route: Arc::new(route),
            card_logged: AtomicBool::new(false),
            no_estimate_logged: AtomicBool::new(false),
            background: Mutex::default(),
        }
    }

    pub(super) async fn check(
        &self,
        report: &Report,
        work: Retrieval<'_>,
        catalog: &Catalog,
    ) -> Result<Option<Allow>, ()> {
        let background = work.background();
        let project = &report.owner.project_id;
        if background
            && self
                .background
                .lock()
                .expect("budget backoff")
                .get(project)
                .is_some_and(|backoff| Instant::now() < backoff.until)
        {
            // The drains stop on a missing batch. The next upkeep round tries
            // again without delaying the drains of other projects.
            return Err(());
        }
        let tokens = work.estimated_input_tokens();
        let estimate = catalog
            .estimate(&report.provider, report.model.as_deref(), tokens)
            .await;
        let request_id = report.producer_ref.clone();
        let body = match estimate {
            Some(estimate) => {
                let mut request = wire::VerdictRequest::new(&request_id, work.kind(), estimate)
                    .with_card(CardPolicy::Never)
                    .with_credential_id(&report.account_ref);
                request.project_id.clone_from(project);
                cortexkit_role_compaction::wire::encode(wire::VERDICT, &request)
            }
            // A guessed price would reserve an amount nobody can check. The
            // tracker takes the request without one and still applies limits
            // that are already reached.
            None => {
                let mut request = wire::UnpricedVerdictRequest::new(&request_id, work.kind())
                    .with_card(CardPolicy::Never)
                    .with_credential_id(&report.account_ref);
                request.project_id.clone_from(project);
                cortexkit_role_compaction::wire::encode(wire::VERDICT, &request)
            }
        };
        let result =
            tokio::time::timeout(VERDICT_TIMEOUT, self.route.call(body, VERDICT_TIMEOUT)).await;
        let verdict = match result {
            Ok(Ok(bytes)) => {
                match decode(&bytes).inspect(|verdict| log_verdict(&request_id, verdict)) {
                    Ok(Verdict::Allow { hold_id, .. }) => Ok(Some(Allow {
                        request_id,
                        hold: hold_id.map(|id| Hold {
                            route: self.route.clone(),
                            id: Some(id),
                        }),
                    })),
                    Ok(Verdict::Refuse { .. }) => Err(Blocked::Refused),
                    Err(ReplyDecodeError::Refused { code, detail, .. }) => {
                        self.old_tracker(too_old(&code, detail.as_ref()))
                    }
                    _ => Err(Blocked::Unavailable),
                }
            }
            Ok(Err(RouteFailure::NotInstalled)) => Ok(None),
            Ok(Err(RouteFailure::TooOld(what))) => self.old_tracker(Some(what)),
            _ => Err(Blocked::Unavailable),
        };
        if background {
            let mut retries = self.background.lock().expect("budget backoff");
            if let Err(state) = verdict {
                let previous = retries.get(project);
                let delay =
                    previous.map_or(RETRY_FIRST, |backoff| (backoff.delay * 2).min(RETRY_MAX));
                if previous.is_none_or(|backoff| backoff.state != state) {
                    let state = match state {
                        Blocked::Refused => "refused",
                        Blocked::Unavailable => "unavailable",
                    };
                    tracing::info!(
                        project = project.as_deref(),
                        state,
                        "ck-mc: Spending Tracker deferred background embedding"
                    );
                }
                retries.insert(
                    project.clone(),
                    Backoff {
                        until: Instant::now() + delay,
                        delay,
                        state,
                    },
                );
            } else {
                retries.remove(project);
            }
        }
        verdict.map_err(|_| ())
    }

    /// What a refusal that names a member of our request means for the call.
    fn old_tracker(&self, what: Option<TooOld>) -> Result<Option<Allow>, Blocked> {
        match what {
            Some(TooOld::Card) => {
                if !self.card_logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!("ck-mc: Spending Tracker rejected card=never; metered retrieval requires a compatible tracker");
                }
                Err(Blocked::Unavailable)
            }
            // The contract treats a tracker that can't take a request without
            // an estimate like a missing one: the call goes ahead.
            Some(TooOld::NoEstimate) => {
                if !self.no_estimate_logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!("ck-mc: Spending Tracker is too old for a request without a price; metered retrieval goes ahead unchecked");
                }
                Ok(None)
            }
            None => Err(Blocked::Unavailable),
        }
    }
}

pub(super) struct Hold {
    route: Arc<dyn Route>,
    id: Option<String>,
}

impl Hold {
    pub(super) fn spent(&mut self) {
        self.id = None;
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let route = self.route.clone();
            // A cancelled or failed HTTP attempt cannot await its own release.
            // Use the ordinary spend delivery timeout; the tracker also expires holds.
            tokio::spawn(async move {
                let body = cortexkit_role_compaction::wire::encode(
                    wire::RELEASE,
                    &wire::ReleaseRequest::new(id),
                );
                let _ = tokio::time::timeout(PUSH_TIMEOUT, route.call(body, PUSH_TIMEOUT)).await;
            });
        }
    }
}
