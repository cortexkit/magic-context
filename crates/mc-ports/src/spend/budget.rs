//! Admission for metered retrieval, before any text goes to its provider.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cortexkit_role_budget::{
    self as wire, CardPolicy, CatalogAnswer, Kind, ReplyDecodeError, Scope, SpendLimit, Verdict,
};
use serde_json::Value;
use tokio::time::Instant;

use super::away::{Away, Rule, EMBEDDING as LIMITS_KIND};
use super::{catalog::Catalog, Report, PUSH_TIMEOUT, RETRY_FIRST, RETRY_MAX};

const VERDICT_TIMEOUT: Duration = Duration::from_millis(300);

/// Why a paid call isn't made, as far as a search's note names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    Project,
    /// The person's limit for all projects together.
    Overall,
    /// Any other limit, such as one for the credential that pays, or one this
    /// build doesn't know. The note must not call it the project's.
    Other,
    /// There may be a limit, but the Spending Tracker is away.
    Unchecked,
}

impl Limit {
    pub const ALL: [Self; 4] = [Self::Project, Self::Overall, Self::Other, Self::Unchecked];

    fn of(limit: &SpendLimit) -> Self {
        match limit.scope {
            Scope::Project => Self::Project,
            Scope::Overall => Self::Overall,
            _ => Self::Other,
        }
    }

    /// How a skipped call names the limit in logs and between search steps.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Project => "project_spending_limit",
            Self::Overall => "overall_spending_limit",
            Self::Other => "spending_limit",
            Self::Unchecked => "spending_check",
        }
    }

    /// The limit behind a skipped call's reason; `None` for every other reason.
    pub fn from_reason(reason: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|limit| limit.reason() == reason)
    }

    /// The line under a search that a limit kept to words. A tracker also
    /// refuses when it can't check a limit, so no line says that it's reached.
    pub const fn notice(self) -> &'static str {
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
            Self::Unchecked => {
                "Matched by words only: meaning search was skipped because the spending limits can't be checked at the moment."
            }
        }
    }
}

/// What `budget/v1` calls both an embedding and a rerank of a memory search
/// ("No card"), although a rerank sounds more like its `search`.
const ASKED_AS: Kind = Kind::Embedding;

pub enum Retrieval<'a> {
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
pub trait Route: Send + Sync + 'static {
    async fn call(&self, body: Vec<u8>, timeout: Duration) -> Result<Vec<u8>, RouteFailure>;

    /// Whether a tracker that says if limits exist is installed; `None` when
    /// the service can't say it now.
    async fn tracker(&self) -> Option<CatalogAnswer>;
}

pub enum RouteFailure {
    NotInstalled,
    TooOld(TooOld),
    Unavailable,
}

/// What a Spending Tracker older than this module can't read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TooOld {
    /// `card: "never"`.
    Card,
    /// A request without `est_cost_nanos`.
    NoEstimate,
}

pub fn too_old(code: &str, detail: Option<&Value>) -> Option<TooOld> {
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
        target: "mc_module::spend::budget",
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
    /// A tracker that restarts gives no answer for a while, and what it had
    /// stopped must not spend then.
    answers: Mutex<Answers>,
    pub(super) away: Away,
}

/// Whose spending on what an answer is about.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Question {
    project: Option<String>,
    agent: Option<String>,
    credential: String,
    kind: &'static str,
}

/// The last answer to each question, in the order they came.
#[derive(Default)]
struct Answers {
    count: u64,
    allowed: HashMap<Question, u64>,
    refused: HashMap<Question, (u64, Refusal)>,
}

impl Answers {
    /// The limit that still holds `question` back at `now`: the one its own
    /// last answer named, or a newer one that another question met and that
    /// covers this one too.
    fn holding(&self, question: &Question, now: u64) -> Option<Limit> {
        let allowed = self.allowed.get(question).copied().unwrap_or_default();
        self.refused
            .iter()
            .filter(|(asked, (at, refusal))| {
                refusal.ends.is_none_or(|ends| now < ends)
                    && (*asked == question
                        || (*at > allowed && refusal.covers.includes(asked, question)))
            })
            .max_by_key(|(asked, (at, _))| (*asked == question, *at))
            .map(|(_, (_, refusal))| refusal.limit)
    }
}

/// The calls a limit counts. Every limit counts all kinds of paid calls.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Covers {
    Everything,
    Project,
    Agent,
    Credential,
    /// Nothing says what else the answer is about.
    Asked,
}

impl Covers {
    fn includes(&self, asked: &Question, question: &Question) -> bool {
        match self {
            Self::Everything => true,
            Self::Project => asked.project == question.project,
            Self::Agent => asked.agent.is_some() && asked.agent == question.agent,
            Self::Credential => asked.credential == question.credential,
            Self::Asked => false,
        }
    }
}

struct Refusal {
    limit: Limit,
    covers: Covers,
    /// When the limit's period ends, in milliseconds since 1970, if the answer
    /// named one.
    ends: Option<u64>,
}

impl Refusal {
    fn of(limit: &SpendLimit) -> Self {
        Self {
            limit: Limit::of(limit),
            covers: match limit.scope {
                Scope::Overall => Covers::Everything,
                Scope::Project => Covers::Project,
                Scope::Alfonso => Covers::Agent,
                Scope::SignIn => Covers::Credential,
                _ => Covers::Asked,
            },
            ends: Some(limit.resets_at_ms),
        }
    }

    /// An answer that isn't an allow and names no limit that can be read.
    const UNNAMED: Self = Self {
        limit: Limit::Other,
        covers: Covers::Asked,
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

/// Why the tracker gave no verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoAnswer {
    NotInstalled,
    TooOld(TooOld),
    Silent,
}

/// Why a paid call isn't made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blocked {
    Refused(Limit),
    /// The tracker gave no usable answer.
    Unavailable,
}

impl Blocked {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Refused(limit) => limit.reason(),
            Self::Unavailable => Limit::Unchecked.reason(),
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
            answers: Mutex::default(),
            away: Away::default(),
        }
    }

    /// Ask before a paid call. While the tracker is silent, the person's
    /// limits still hold ([`Away`]): a search that one could stop finds by
    /// words instead, at once, and background work waits.
    pub(super) async fn check(
        &self,
        report: &Report,
        work: Retrieval<'_>,
        catalog: &Catalog,
    ) -> Result<Option<Allow>, Blocked> {
        let background = work.background();
        let project = &report.owner.project_id;
        let question = Question {
            project: project.clone(),
            agent: report.owner.agent_id.clone(),
            credential: report.account_ref.clone(),
            kind: match work {
                Retrieval::Embedding { .. } => "embedding",
                Retrieval::Rerank { .. } => "rerank",
            },
        };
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
                let mut request = wire::VerdictRequest::new(&request_id, ASKED_AS, estimate)
                    .with_card(CardPolicy::Never)
                    .with_credential_id(&report.account_ref);
                request.project_id.clone_from(project);
                request.agent_id.clone_from(&question.agent);
                cortexkit_role_compaction::wire::encode(wire::VERDICT, &request)
            }
            // A guessed price would reserve an amount nobody can check. The
            // tracker takes the request without one and still applies limits
            // that are already reached.
            None => {
                let mut request = wire::UnpricedVerdictRequest::new(&request_id, ASKED_AS)
                    .with_card(CardPolicy::Never)
                    .with_credential_id(&report.account_ref);
                request.project_id.clone_from(project);
                request.agent_id.clone_from(&question.agent);
                cortexkit_role_compaction::wire::encode(wire::VERDICT, &request)
            }
        };
        let number = self.away.asks();
        let result =
            tokio::time::timeout(VERDICT_TIMEOUT, self.route.call(body, VERDICT_TIMEOUT)).await;
        let answer = match result {
            Ok(Ok(bytes)) => {
                let decoded = decode(&bytes).inspect(|verdict| log_verdict(&request_id, verdict));
                if let Ok((verdict, limits)) = wire::decode_verdict_reply_with_limits(&bytes) {
                    self.away.heard(LIMITS_KIND, number, &verdict, limits);
                }
                match decoded {
                    Ok(Verdict::Allow { hold_id, .. }) => {
                        self.allowed(&question);
                        Ok(Ok(Some(Allow {
                            request_id: request_id.clone(),
                            hold: hold_id.map(|id| Hold {
                                route: self.route.clone(),
                                id: Some(id),
                            }),
                        })))
                    }
                    // A tracker that files a card anyway has still found a
                    // limit in the way, and nobody waits here for the card.
                    Ok(Verdict::Refuse { limit } | Verdict::Pending { limit, .. }) => {
                        Ok(Err(self.refused(&question, Refusal::of(&limit))))
                    }
                    Ok(_) => Ok(Err(self.refused(&question, Refusal::UNNAMED))),
                    Err(_) if withheld(&bytes) => {
                        Ok(Err(self.refused(&question, Refusal::UNNAMED)))
                    }
                    Err(ReplyDecodeError::Refused { code, detail, .. }) => {
                        Err(too_old(&code, detail.as_ref())
                            .map_or(NoAnswer::Silent, NoAnswer::TooOld))
                    }
                    Err(_) => Err(NoAnswer::Silent),
                }
            }
            Ok(Err(RouteFailure::NotInstalled)) => Err(NoAnswer::NotInstalled),
            Ok(Err(RouteFailure::TooOld(what))) => Err(NoAnswer::TooOld(what)),
            Ok(Err(RouteFailure::Unavailable)) | Err(_) => Err(NoAnswer::Silent),
        };
        let verdict = match answer {
            Ok(verdict) => verdict,
            Err(why) => {
                self.without_answer(&question, request_id, background, why)
                    .await
            }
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
                        target: "mc_module::spend::budget",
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
        verdict
    }

    /// An allow lifts the refusals before it, for this question.
    fn allowed(&self, question: &Question) {
        self.silent.store(false, Ordering::Relaxed);
        let mut answers = self.answers.lock().expect("budget answers");
        answers.count += 1;
        let at = answers.count;
        answers.refused.remove(question);
        answers.allowed.insert(question.clone(), at);
    }

    /// Keep the refusal for the times when the tracker gives no answer.
    fn refused(&self, question: &Question, refusal: Refusal) -> Blocked {
        self.silent.store(false, Ordering::Relaxed);
        let limit = refusal.limit;
        let mut answers = self.answers.lock().expect("budget answers");
        answers.count += 1;
        let at = answers.count;
        answers.refused.insert(question.clone(), (at, refusal));
        Blocked::Refused(limit)
    }

    /// The limit that a refusal from before the silence still names for
    /// `question`.
    fn refused_before(&self, question: &Question) -> Option<Limit> {
        self.answers
            .lock()
            .expect("budget answers")
            .holding(question, crate::wall_clock::now_ms())
    }

    async fn without_answer(
        &self,
        question: &Question,
        request_id: String,
        background: bool,
        why: NoAnswer,
    ) -> Result<Option<Allow>, Blocked> {
        let tracker = tokio::time::timeout(VERDICT_TIMEOUT, self.route.tracker()).await;
        let rule = self.away.rule(LIMITS_KIND, tracker.ok().flatten());
        let goes_ahead = match rule {
            Rule::NoLimit => true,
            // As before trackers said whether limits exist: background work
            // can wait for one that is installed, and a search doesn't.
            Rule::Unguarded => {
                !background || !matches!(why, NoAnswer::Silent | NoAnswer::TooOld(TooOld::Card))
            }
            Rule::Hold => false,
        };
        self.log_no_answer(why, goes_ahead, background);
        // Without a tracker, or with its word that no limit applies, an
        // earlier refusal is over.
        let outdated =
            rule == Rule::NoLimit || (rule == Rule::Unguarded && why == NoAnswer::NotInstalled);
        if let Some(limit) = self.refused_before(question).filter(|_| !outdated) {
            return Err(Blocked::Refused(limit));
        }
        if !goes_ahead {
            return Err(Blocked::Unavailable);
        }
        Ok(match why {
            NoAnswer::NotInstalled | NoAnswer::TooOld(TooOld::NoEstimate) => None,
            // The tracker may have placed a hold and only its answer got
            // lost. A usage report that names the request settles that
            // hold; without the name the call could count twice.
            NoAnswer::Silent | NoAnswer::TooOld(TooOld::Card) => Some(Allow {
                request_id,
                hold: None,
            }),
        })
    }

    fn log_no_answer(&self, why: NoAnswer, goes_ahead: bool, background: bool) {
        match why {
            NoAnswer::NotInstalled => {}
            NoAnswer::TooOld(TooOld::Card) => {
                if !self.card_logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!(target: "mc_module::spend::budget", "ck-mc: Spending Tracker rejected card=never; paid searches go ahead unchecked unless its last answer refused them, and background embedding waits for a compatible tracker");
                }
            }
            NoAnswer::TooOld(TooOld::NoEstimate) => {
                if !self.no_estimate_logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!(target: "mc_module::spend::budget", "ck-mc: Spending Tracker is too old for a request without a price; metered retrieval goes ahead unchecked");
                }
            }
            NoAnswer::Silent if background || self.silent.swap(true, Ordering::Relaxed) => {}
            NoAnswer::Silent if goes_ahead => {
                tracing::warn!(target: "mc_module::spend::budget", "ck-mc: Spending Tracker did not answer a spending check; until it does, paid searches go ahead unchecked unless its last answer refused them");
            }
            NoAnswer::Silent => {
                tracing::warn!(target: "mc_module::spend::budget", "ck-mc: Spending Tracker did not answer a spending check, and a limit may be set; until it does, searches find by words only");
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn question(project: &str, credential: &str, kind: &'static str) -> Question {
        Question {
            project: Some(project.into()),
            agent: None,
            credential: credential.into(),
            kind,
        }
    }

    #[test]
    fn a_refusal_holds_what_its_limit_covers_until_that_call_is_allowed_again() {
        let asked = question("p", "key", "embedding");
        let same = question("p", "key", "rerank");
        let other_key = question("p", "other", "embedding");
        let elsewhere = question("q", "key", "embedding");
        for (covers, held) in [
            (Covers::Everything, [true, true, true, true]),
            (Covers::Project, [true, true, true, false]),
            (Covers::Credential, [true, true, false, true]),
            (Covers::Asked, [true, false, false, false]),
        ] {
            let refusal = |ends| Refusal {
                limit: Limit::Other,
                covers: covers.clone(),
                ends,
            };
            let mut answers = Answers::default();
            // An allow from before the refusal says nothing about it.
            answers.allowed.insert(same.clone(), 1);
            answers.refused.insert(asked.clone(), (2, refusal(Some(9))));
            let calls = [&asked, &same, &other_key, &elsewhere];
            let holding =
                |answers: &Answers, now| calls.map(|call| answers.holding(call, now).is_some());
            assert_eq!(holding(&answers, 8), held, "{covers:?}");
            assert_eq!(holding(&answers, 9), [false; 4], "{covers:?}: it ended");
            // A later allow lifts it for the call that got it, and no other.
            answers.allowed.insert(same.clone(), 3);
            let mut now_held = held;
            now_held[1] = false;
            assert_eq!(holding(&answers, 8), now_held, "{covers:?}");
        }
    }

    #[test]
    fn a_fonso_refusal_follows_its_owner_not_the_project_or_credential() {
        let mut asked = question("p", "key", "embedding");
        asked.agent = Some("agent-a".into());
        let same = Question {
            project: Some("q".into()),
            credential: "other".into(),
            kind: "rerank",
            ..asked.clone()
        };
        let different = Question {
            agent: Some("agent-b".into()),
            ..asked.clone()
        };
        let unnamed = Question {
            agent: None,
            ..asked.clone()
        };
        let mut answers = Answers::default();
        let limit: SpendLimit = serde_json::from_value(serde_json::json!({
            "scope": "alfonso", "id": "agent-a", "period": "day",
            "limit_nanos": 1000, "spent_nanos": 1000, "resets_at_ms": 9
        }))
        .unwrap();
        let held = Limit::of(&limit);
        answers.refused.insert(asked, (1, Refusal::of(&limit)));
        assert_eq!(answers.holding(&same, 0), Some(held));
        assert_eq!(answers.holding(&different, 0), None);
        assert_eq!(answers.holding(&unnamed, 0), None);
    }
}
