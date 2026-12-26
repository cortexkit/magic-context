//! Admission for metered retrieval, before any text goes to its provider.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cortexkit_role_budget::{
    self as wire, CardPolicy, Kind, ReplyDecodeError, Scope, SpendLimit, Verdict,
};
use serde_json::Value;
use tokio::time::Instant;

use super::{catalog::Catalog, Report, PUSH_TIMEOUT, RETRY_FIRST, RETRY_MAX};

const VERDICT_TIMEOUT: Duration = Duration::from_millis(300);

/// The limit that refused a paid call, as far as a search's note names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Limit {
    Project,
    /// The person's limit for all projects together.
    Overall,
    /// Any other limit, such as one for the credential that pays, or one this
    /// build doesn't know. The note must not call it the project's.
    Other,
}

impl Limit {
    pub(crate) const ALL: [Self; 3] = [Self::Project, Self::Overall, Self::Other];

    fn of(limit: &SpendLimit) -> Self {
        match limit.scope {
            Scope::Project => Self::Project,
            Scope::Overall => Self::Overall,
            _ => Self::Other,
        }
    }

    /// How a skipped call names the limit in logs and between search steps.
    pub(crate) const fn reason(self) -> &'static str {
        match self {
            Self::Project => "project_spending_limit",
            Self::Overall => "overall_spending_limit",
            Self::Other => "spending_limit",
        }
    }

    /// The limit behind a skipped call's reason; `None` for every other reason.
    pub(crate) fn from_reason(reason: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|limit| limit.reason() == reason)
    }

    /// The line under a search that a limit kept to words. A tracker also
    /// refuses when it can't check a limit, so no line says that it's reached.
    pub(crate) const fn notice(self) -> &'static str {
        match self {
            Self::Project => {
                "Matched by words only: meaning search was skipped because of the project's spending limit."
            }
            Self::Overall => {
                "Matched by words only: meaning search was skipped because of the spending limit for all projects."
            }
            Self::Other => {
                "Matched by words only: meaning search was skipped because of a spending limit."
            }
        }
    }
}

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
    /// Set while the tracker leaves searches without an answer, so an outage
    /// gets one log line and not one for each search.
    silent: AtomicBool,
    background: Mutex<HashMap<Option<String>, Backoff>>,
    /// The last answers that weren't an allow. A tracker that restarts gives
    /// no answer for a while, and a project it had stopped must not spend then.
    refusals: Mutex<HashMap<Question, Refusal>>,
}

/// Whose spending on what an answer is about.
type Question = (Option<String>, &'static str);

struct Refusal {
    limit: Limit,
    /// When the limit's period ends, in milliseconds since 1970, if the answer
    /// named one.
    ends: Option<u64>,
}

impl Refusal {
    fn of(limit: &SpendLimit) -> Self {
        Self {
            limit: Limit::of(limit),
            ends: Some(limit.resets_at_ms),
        }
    }

    /// An answer that isn't an allow and names no limit that can be read.
    const UNNAMED: Self = Self {
        limit: Limit::Other,
        ends: None,
    };
}

/// Whether an answer that didn't decode still says anything but allow, such as
/// a decision added later. That is a refusal; every other unreadable answer is
/// none at all.
fn withheld(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|reply| Some(reply["result"]["decision"].as_str()? != "allow"))
        .unwrap_or(false)
}

impl std::fmt::Debug for Budget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Budget").finish_non_exhaustive()
    }
}

/// Why a paid call isn't made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Blocked {
    Refused(Limit),
    /// The tracker gave no usable answer. Only background work waits for one.
    Unavailable,
}

impl Blocked {
    pub(crate) const fn reason(self) -> &'static str {
        match self {
            Self::Refused(limit) => limit.reason(),
            Self::Unavailable => "spending_check",
        }
    }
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
            silent: AtomicBool::new(false),
            background: Mutex::default(),
            refusals: Mutex::default(),
        }
    }

    /// Ask before a paid call. Only a limit that says no stops a search: when
    /// the tracker is silent the search goes ahead, as it does without a
    /// tracker, unless its last answer was a refusal that still holds.
    /// Background work can wait, so it waits for the answer.
    pub(super) async fn check(
        &self,
        report: &Report,
        work: Retrieval<'_>,
        catalog: &Catalog,
    ) -> Result<Option<Allow>, Blocked> {
        let background = work.background();
        let project = &report.owner.project_id;
        let question = (
            project.clone(),
            match work {
                Retrieval::Embedding { .. } => "embedding",
                Retrieval::Rerank { .. } => "rerank",
            },
        );
        if background {
            // The drains stop on a missing batch. The next upkeep round tries
            // again without delaying the drains of other projects.
            let retries = self.background.lock().expect("budget backoff");
            if let Some(backoff) = retries
                .get(project)
                .filter(|backoff| Instant::now() < backoff.until)
            {
                return Err(backoff.state);
            }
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
                    Ok(Verdict::Allow { hold_id, .. }) => {
                        self.allowed(&question);
                        Ok(Some(Allow {
                            request_id: request_id.clone(),
                            hold: hold_id.map(|id| Hold {
                                route: self.route.clone(),
                                id: Some(id),
                            }),
                        }))
                    }
                    // A tracker that files a card anyway has still found a
                    // limit in the way, and nobody waits here for the card.
                    Ok(Verdict::Refuse { limit } | Verdict::Pending { limit, .. }) => {
                        Err(self.refused(&question, Refusal::of(&limit)))
                    }
                    Ok(_) => Err(self.refused(&question, Refusal::UNNAMED)),
                    Err(ReplyDecodeError::Refused { code, detail, .. }) => {
                        self.old_tracker(too_old(&code, detail.as_ref()), &question, background)
                    }
                    Err(_) if withheld(&bytes) => Err(self.refused(&question, Refusal::UNNAMED)),
                    Err(_) => Err(self.no_answer(background)),
                }
            }
            Ok(Err(RouteFailure::NotInstalled)) => Ok(None),
            Ok(Err(RouteFailure::TooOld(what))) => {
                self.old_tracker(Some(what), &question, background)
            }
            _ => Err(self.no_answer(background)),
        };
        if background {
            let mut retries = self.background.lock().expect("budget backoff");
            if let Err(state) = verdict {
                let previous = retries.get(project);
                let delay =
                    previous.map_or(RETRY_FIRST, |backoff| (backoff.delay * 2).min(RETRY_MAX));
                if previous.is_none_or(|backoff| backoff.state != state) {
                    let state = match state {
                        Blocked::Refused(_) => "refused",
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
        match verdict {
            Err(Blocked::Unavailable) if !background => {
                if let Some(limit) = self.refused_before(&question) {
                    return Err(Blocked::Refused(limit));
                }
                // The tracker may have placed a hold and only its answer got
                // lost. A usage report that names the request settles that
                // hold; without the name the call could count twice.
                Ok(Some(Allow {
                    request_id,
                    hold: None,
                }))
            }
            verdict => verdict,
        }
    }

    /// An allow lifts the refusal before it.
    fn allowed(&self, question: &Question) {
        self.silent.store(false, Ordering::Relaxed);
        self.refusals
            .lock()
            .expect("budget refusals")
            .remove(question);
    }

    /// Keep the refusal for the times when the tracker gives no answer.
    fn refused(&self, question: &Question, refusal: Refusal) -> Blocked {
        self.silent.store(false, Ordering::Relaxed);
        let limit = refusal.limit;
        self.refusals
            .lock()
            .expect("budget refusals")
            .insert(question.clone(), refusal);
        Blocked::Refused(limit)
    }

    /// The limit of the last answer to `question`, if that was a refusal and
    /// the limit's period isn't over.
    fn refused_before(&self, question: &Question) -> Option<Limit> {
        let refusals = self.refusals.lock().expect("budget refusals");
        refusals
            .get(question)
            .filter(|refusal| {
                refusal
                    .ends
                    .is_none_or(|ends| crate::clock_note::now_ms() < ends)
            })
            .map(|refusal| refusal.limit)
    }

    fn no_answer(&self, background: bool) -> Blocked {
        if !background && !self.silent.swap(true, Ordering::Relaxed) {
            tracing::warn!("ck-mc: Spending Tracker did not answer a spending check; until it does, paid searches go ahead unchecked unless its last answer refused them");
        }
        Blocked::Unavailable
    }

    /// What a refusal that names a member of our request means for the call.
    fn old_tracker(
        &self,
        what: Option<TooOld>,
        question: &Question,
        background: bool,
    ) -> Result<Option<Allow>, Blocked> {
        match what {
            Some(TooOld::Card) => {
                if !self.card_logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!("ck-mc: Spending Tracker rejected card=never; paid searches go ahead unchecked unless its last answer refused them, and background embedding waits for a compatible tracker");
                }
                Err(Blocked::Unavailable)
            }
            // The contract treats a tracker that can't take a request without
            // an estimate like a missing one: the call goes ahead, unless an
            // earlier refusal holds.
            Some(TooOld::NoEstimate) => {
                if !self.no_estimate_logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!("ck-mc: Spending Tracker is too old for a request without a price; metered retrieval goes ahead unchecked");
                }
                match self.refused_before(question) {
                    Some(limit) => Err(Blocked::Refused(limit)),
                    None => Ok(None),
                }
            }
            None => Err(self.no_answer(background)),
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
