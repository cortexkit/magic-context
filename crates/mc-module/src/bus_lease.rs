use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use super::{
    now_ms, refusal_class, Credential, CredentialError, CredentialProvider, RefusalClass,
    RENEW_WITHIN_S,
};

const FIRST_ISSUE_PAUSE: Duration = Duration::from_secs(5);
const MAX_ISSUE_PAUSE: Duration = Duration::from_secs(60);
/// The longest pause while ck-bus itself isn't ready and this module never
/// had a key. After a restart of the computer that lasts until the person
/// opens the vault, however long, and then the module should be back at once.
/// Nothing is issued by such an attempt, and it stays on this computer.
const STARTUP_PAUSE: Duration = Duration::from_secs(10);
const UNKNOWN_GRACE: Duration = Duration::from_secs(120);

#[derive(Default)]
struct Auth {
    nats_refused_at: Option<Instant>,
    disconnected_at: Option<Instant>,
    sign_error: Option<CredentialError>,
    sign_reported: bool,
    signed: bool,
}

/// A retired socket can still report errors. NATS refusal belongs to that
/// socket; a refusal from ck-bus applies to every socket holding its key.
pub(super) struct LocalLease {
    pub(super) route: Arc<dyn CredentialProvider>,
    pub(super) credential: Mutex<Credential>,
    auth: Mutex<Auth>,
    key_refusal: Arc<Mutex<Option<CredentialError>>>,
    renewed: bool,
}

impl LocalLease {
    fn new(
        route: Arc<dyn CredentialProvider>,
        credential: Credential,
        renewed: bool,
        key_refusal: Arc<Mutex<Option<CredentialError>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            route,
            credential: Mutex::new(credential),
            auth: Mutex::default(),
            key_refusal,
            renewed,
        })
    }

    pub(super) fn expires(&self) -> i64 {
        self.credential.lock().unwrap().exp
    }

    pub(super) fn needs_renewal(&self) -> bool {
        self.expires() - now_ms() / 1000 < RENEW_WITHIN_S
    }

    pub(super) fn same_key(&self, other: &Self) -> bool {
        let key = self.credential.lock().unwrap().credential_public.clone();
        key == other.credential.lock().unwrap().credential_public
    }

    pub(super) fn record_nats_refusal(&self) {
        self.auth
            .lock()
            .unwrap()
            .nats_refused_at
            .get_or_insert_with(Instant::now);
    }

    pub(super) fn record_sign(&self, error: Option<CredentialError>) {
        if let Some(refusal) = error
            .as_ref()
            .filter(|error| refusal_class(error) == Some(RefusalClass::Fresh))
        {
            *self.key_refusal.lock().unwrap() = Some(refusal.clone());
        }
        let mut auth = self.auth.lock().unwrap();
        auth.signed = error.is_none();
        auth.sign_reported = false;
        auth.sign_error = error;
    }

    pub(super) fn auth_failed(&self) -> bool {
        self.blocked_sign().is_some()
    }

    /// A terminal maintenance answer slows the owner's retry but does not
    /// decide whether the installed socket may sign a reconnect nonce.
    pub(super) fn refuses_nonce(&self) -> bool {
        self.nats_refused()
            || self.sign_error().is_some_and(|error| {
                matches!(refusal_class(&error), Some(RefusalClass::Fresh) | None)
            })
    }

    pub(super) fn blocked_sign(&self) -> Option<String> {
        let refusal = self.sign_error().filter(|error| {
            !matches!(
                refusal_class(error),
                Some(RefusalClass::Retry | RefusalClass::Transport)
            )
        });
        refusal.map(|error| error.code().to_owned()).or_else(|| {
            self.nats_refused()
                .then(|| "nats_credential_refused".into())
        })
    }

    pub(super) fn dial_error(&self) -> String {
        if let Some(error) = self.sign_error() {
            error.code().into()
        } else if self.nats_refused() {
            "nats_credential_refused".into()
        } else {
            "nats_connect_failed".into()
        }
    }

    fn sign_error(&self) -> Option<CredentialError> {
        self.key_refusal
            .lock()
            .unwrap()
            .clone()
            .or_else(|| self.auth.lock().unwrap().sign_error.clone())
    }

    fn new_sign_error(&self) -> Option<CredentialError> {
        if let Some(refusal) = self.key_refusal.lock().unwrap().clone() {
            return Some(refusal);
        }
        let mut auth = self.auth.lock().unwrap();
        if auth.sign_reported {
            return None;
        }
        auth.sign_reported = true;
        auth.sign_error.clone()
    }

    pub(super) fn nats_refused_at(&self) -> Option<Instant> {
        self.auth.lock().unwrap().nats_refused_at
    }

    pub(super) fn record_connected(&self) {
        self.auth.lock().unwrap().disconnected_at = None;
    }

    pub(super) fn record_disconnected(&self) {
        self.auth
            .lock()
            .unwrap()
            .disconnected_at
            .get_or_insert_with(Instant::now);
    }

    pub(super) fn disconnected_at(&self) -> Option<Instant> {
        self.auth.lock().unwrap().disconnected_at
    }

    pub(super) fn key_refused(&self) -> bool {
        self.key_refusal
            .lock()
            .unwrap()
            .as_ref()
            .and_then(refusal_class)
            == Some(RefusalClass::Fresh)
    }

    fn nats_refused(&self) -> bool {
        self.nats_refused_at().is_some()
    }

    fn signed(&self) -> bool {
        self.auth.lock().unwrap().signed
    }
}

enum Issue {
    Startup,
    Refusal,
    Unclassified(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CredentialCall {
    Sign,
    Renew,
    Issue,
}

struct TerminalRetry {
    error: CredentialError,
    call: CredentialCall,
    retry_at: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SocketStatus {
    Usable,
    Down(Option<Instant>),
}

struct Outage {
    since: Instant,
    /// The latest answer about the key, if it is unclassified. Known
    /// answers clear this; transport errors leave it alone.
    unknown: Option<String>,
}

struct RetryPause {
    error: String,
    retry_at: Instant,
    next_pause: Duration,
}

impl RetryPause {
    /// Reserve the next attempt before I/O. A caller that stops waiting
    /// cannot remove the backoff for the call it already started.
    fn reserve(slot: &mut Option<Self>, pending: &str, now: Instant) {
        let previous = slot.take();
        let delay = previous
            .as_ref()
            .map_or(FIRST_ISSUE_PAUSE, |pause| pause.next_pause);
        let error = previous.map_or_else(|| pending.to_owned(), |pause| pause.error);
        *slot = Some(Self {
            error,
            retry_at: now + delay,
            next_pause: (delay * 2).min(MAX_ISSUE_PAUSE),
        });
    }
}

fn keep_or_error<T>(status: SocketStatus, error: String) -> Result<Option<T>, String> {
    match status {
        SocketStatus::Usable => Ok(None),
        SocketStatus::Down(_) => Err(error),
    }
}

fn warn_kept_socket(step: &'static str, code: &str) {
    tracing::warn!(
        step,
        code,
        "ck-mc: bus: credential maintenance failed; keeping the working connection"
    );
}

/// One owner serializes both the credential calls and the dial. Keep the
/// current key even when no socket can be installed. Once replacement is
/// required, only the issue RPC runs until it succeeds. A terminal refusal
/// slows the refused call down so a later grant can take effect in-process.
#[derive(Default)]
pub(super) struct LeaseOwner {
    lease: Option<Arc<LocalLease>>,
    issue: Option<Issue>,
    next_issue: Option<Instant>,
    /// The ordinary pre-I/O reservation, kept separately when a terminal
    /// answer installs its own later deadline in `next_issue`.
    issue_retry_at: Option<Instant>,
    issue_pause: Duration,
    outage: Option<Outage>,
    next_fallback: Option<Instant>,
    renew_pause: Option<RetryPause>,
    dial_pause: Option<RetryPause>,
    terminal: Option<TerminalRetry>,
    #[cfg(test)]
    pause_clock: Option<Arc<Mutex<Option<Instant>>>>,
}

impl LeaseOwner {
    #[cfg(test)]
    pub(super) fn with_test_pause_clock(clock: Arc<Mutex<Option<Instant>>>) -> Self {
        Self {
            pause_clock: Some(clock),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn keep_dial_pause_pending(&mut self) {
        // Keep this dial pause pending while the test advances terminal time.
        // A due terminal retry must not consult that ordinary pause.
        let retry_at = self.pause_now() + Duration::from_secs(86_400);
        if let Some(pause) = &mut self.dial_pause {
            pause.retry_at = retry_at;
        }
    }

    fn pause_now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self
            .pause_clock
            .as_ref()
            .and_then(|clock| *clock.lock().unwrap())
        {
            return now;
        }
        Instant::now()
    }

    pub(super) async fn open<T, F: Future<Output = Result<T, String>>>(
        &mut self,
        provider: impl Future<Output = Result<Arc<dyn CredentialProvider>, String>>,
        dial: impl Fn(Arc<LocalLease>) -> F,
        socket: impl Fn() -> SocketStatus,
    ) -> Result<Option<T>, String> {
        let status = socket();
        self.sample(status);
        if matches!(self.issue, Some(Issue::Unclassified(_))) && status == SocketStatus::Usable {
            self.abandon_fallback();
            return Ok(None);
        }
        if self
            .terminal
            .as_ref()
            .is_some_and(|retry| retry.call != CredentialCall::Issue)
        {
            // A native reconnect may have obtained a definitive rejection
            // after the owner received a terminal maintenance answer.
            if let Some(error) = self
                .lease
                .as_ref()
                .and_then(|lease| lease.sign_error())
                .filter(|error| refusal_class(error) == Some(RefusalClass::Fresh))
            {
                self.observe(&error, CredentialCall::Sign);
            }
        }
        let retry = match self.terminal_retry() {
            Ok(retry) => retry,
            Err(error) => return keep_or_error(socket(), error),
        };
        if self.lease.is_none() {
            self.issue.get_or_insert(Issue::Startup);
        }
        if retry.is_none()
            && self.issue.is_none()
            && !self.lease.as_ref().is_some_and(|lease| lease.key_refused())
        {
            if let Some(pause) = &self.dial_pause {
                if self.pause_now() < pause.retry_at {
                    let error = pause.error.clone();
                    self.consider_fallback();
                    if self.issue.is_none() {
                        return keep_or_error(socket(), error);
                    }
                }
            }
        }
        if self.issue.is_some() {
            self.check_issue_pause()?;
        }
        let (route, mut booked_issue) = match &self.lease {
            Some(lease) => (lease.route.clone(), None),
            None => {
                // Route setup and the issue RPC are one startup attempt. A
                // failed or cancelled route setup still spaces the next one.
                let booked = self.reserve_issue()?;
                let route = match provider.await {
                    Ok(route) => route,
                    Err(error) => {
                        self.bus_is_starting();
                        return Err(error);
                    }
                };
                (route, Some(booked))
            }
        };
        let mut issued = false;
        loop {
            let next = if self.issue.is_some() {
                if matches!(self.issue, Some(Issue::Unclassified(_)))
                    && socket() == SocketStatus::Usable
                {
                    self.sample(SocketStatus::Usable);
                    self.abandon_fallback();
                    return Ok(None);
                }
                let started = match booked_issue.take() {
                    Some(started) => started,
                    None => self.reserve_issue()?,
                };
                let new = self.issue_key(&route, started).await?;
                issued = true;
                new
            } else {
                let previous = self.lease.as_ref().unwrap().clone();
                match self.next_lease(&previous, retry, &socket).await {
                    Ok(Some(next)) => next,
                    Ok(None) => return Ok(None),
                    Err(_) if self.issue.is_some() => continue,
                    Err(error) => return Err(error),
                }
            };
            // Save a successful issue or renewal before attempting the dial.
            // Neither a dial failure nor cancellation loses the credential.
            self.lease = Some(next.clone());
            if retry == Some(CredentialCall::Sign) && self.terminal.is_some() {
                self.reserve_terminal_attempt();
            } else {
                let now = self.pause_now();
                RetryPause::reserve(&mut self.dial_pause, "nats_connect_backoff", now);
            }
            let result = dial(next.clone()).await;
            if retry == Some(CredentialCall::Sign) && (next.signed() || result.is_ok()) {
                self.recovered();
            }
            match result {
                Ok(connected) => {
                    self.outage = None;
                    self.dial_pause = None;
                    // Issuing a credential is not yet a recovery. Until a dial
                    // works, keep the accumulated pause if issue is needed again.
                    self.issue_pause = Duration::ZERO;
                    self.next_issue = None;
                    self.issue_retry_at = None;
                    return Ok(Some(connected));
                }
                Err(error) => {
                    if let Some(pause) = &mut self.dial_pause {
                        pause.error.clone_from(&error);
                    }
                    let status = socket();
                    self.sample(status);
                    let refusal = next.new_sign_error();
                    if let Some(refusal) = &refusal {
                        self.observe(refusal, CredentialCall::Sign);
                    } else if self.terminal.is_none() && next.nats_refused() && next.renewed {
                        self.answer(Some("nats_refused_renewed_credential"));
                    }
                    self.consider_fallback();
                    if self.issue.is_none() {
                        let keep = status == SocketStatus::Usable && !issued;
                        if keep {
                            warn_kept_socket(
                                if refusal.is_some() { "sign" } else { "dial" },
                                &error,
                            );
                            return Ok(None);
                        }
                        return Err(error);
                    }
                }
            }
        }
    }

    async fn next_lease(
        &mut self,
        lease: &LocalLease,
        retry: Option<CredentialCall>,
        socket: &impl Fn() -> SocketStatus,
    ) -> Result<Option<Arc<LocalLease>>, String> {
        if let Some(error) = retry.is_none().then(|| lease.new_sign_error()).flatten() {
            self.observe(&error, CredentialCall::Sign);
            if self.issue.is_some() {
                return Err(error.code().into());
            }
            if self.terminal.is_some() {
                return keep_or_error(socket(), error.code().into());
            }
        }
        let mut credential = lease.credential.lock().unwrap().clone();
        let renew = match retry {
            Some(CredentialCall::Renew) => true,
            // A sign needs a dial, and NATS cannot use an expired JWT.
            Some(CredentialCall::Sign) => credential.exp <= now_ms() / 1000,
            // A retry with no pending issue does not select a credential call.
            Some(CredentialCall::Issue) | None => lease.nats_refused() || lease.needs_renewal(),
        };
        if renew {
            if let Some(pause) = self.renew_pause.as_ref().filter(|_| retry.is_none()) {
                if self.pause_now() < pause.retry_at {
                    let error = pause.error.clone();
                    self.consider_fallback();
                    return if self.issue.is_some() {
                        Err(error)
                    } else {
                        keep_or_error(socket(), error)
                    };
                }
            }
            if retry.is_some() {
                self.reserve_terminal_attempt();
            } else {
                let now = self.pause_now();
                RetryPause::reserve(&mut self.renew_pause, "ckbus_renew_backoff", now);
            }
            let result = lease.route.renewal(&credential).await.and_then(|renewal| {
                credential
                    .apply(renewal)
                    .and_then(|()| credential.validate())
                    .map_err(CredentialError::Invalid)
            });
            let status = socket();
            self.sample(status);
            match result {
                Ok(()) => {
                    self.renew_pause = None;
                    self.answer(None);
                    if retry == Some(CredentialCall::Renew) {
                        self.recovered();
                    }
                }
                Err(error) => {
                    self.observe(&error, CredentialCall::Renew);
                    self.consider_fallback();
                    let class = refusal_class(&error);
                    if class == Some(RefusalClass::Fresh) {
                        lease.record_sign(Some(error.clone()));
                    }
                    if class == Some(RefusalClass::Terminal) {
                        self.renew_pause = None;
                    } else if let Some(pause) = &mut self.renew_pause {
                        pause.error = error.code().into();
                    }
                    if self.issue.is_some() {
                        return Err(error.code().into());
                    }
                    if status == SocketStatus::Usable {
                        warn_kept_socket("renew", error.code());
                    }
                    return keep_or_error(status, error.code().into());
                }
            }
        }
        Ok(Some(LocalLease::new(
            lease.route.clone(),
            credential,
            renew,
            lease.key_refusal.clone(),
        )))
    }

    fn observe(&mut self, error: &CredentialError, call: CredentialCall) {
        match refusal_class(error) {
            Some(RefusalClass::Fresh) => {
                self.issue = Some(Issue::Refusal);
                self.answer(None);
                let now = self.pause_now();
                if let Some(terminal) = &mut self.terminal {
                    terminal.call = CredentialCall::Issue;
                    terminal.retry_at = now;
                }
            }
            Some(RefusalClass::Terminal) => self.defer_terminal(error, call),
            Some(RefusalClass::Retry) => self.answer(None),
            Some(RefusalClass::Transport) => {}
            None if self.terminal.is_none() => self.answer(Some(error.code())),
            None => {}
        }
    }

    fn terminal_retry(&self) -> Result<Option<CredentialCall>, String> {
        let Some(terminal) = &self.terminal else {
            return Ok(None);
        };
        let now = self.pause_now();
        if now < terminal.retry_at {
            return Err(terminal.error.code().into());
        }
        Ok(Some(terminal.call))
    }

    fn reserve_terminal_attempt(&mut self) {
        // A terminal deadline is reserved immediately before real work, not
        // when a caller merely finds the retry due.
        let retry_at = self.pause_now() + MAX_ISSUE_PAUSE;
        if let Some(terminal) = &mut self.terminal {
            terminal.retry_at = retry_at;
        }
    }

    fn defer_terminal(&mut self, error: &CredentialError, call: CredentialCall) {
        if self.terminal.as_ref().map(|terminal| &terminal.error) != Some(error) {
            tracing::error!(
                code = error.code(),
                "ck-mc: bus: credential maintenance refused"
            );
        }
        // A terminal answer governs the owner's retry, not whether the held
        // key is allowed to try signing a socket reconnect.
        let retry_at = self.pause_now() + MAX_ISSUE_PAUSE;
        if call == CredentialCall::Issue {
            self.next_issue = Some(retry_at);
        }
        self.answer(None);
        self.terminal = Some(TerminalRetry {
            error: error.clone(),
            call,
            retry_at,
        });
    }

    fn abandon_fallback(&mut self) {
        self.issue = None;
        if self
            .terminal
            .as_ref()
            .is_some_and(|retry| retry.call == CredentialCall::Issue)
        {
            self.terminal = None;
            // A terminal fallback request can disappear independently of the
            // ordinary reservation made before that request was sent. Restore
            // the exact original deadline rather than shortening or rebuilding it.
            self.next_issue = self.issue_retry_at;
        }
    }

    fn recovered(&mut self) {
        if self.terminal.take().is_some() {
            tracing::info!("ck-mc: bus: credential works again");
        }
    }

    fn sample(&mut self, status: SocketStatus) {
        match status {
            SocketStatus::Usable => self.outage = None,
            SocketStatus::Down(since) => {
                if self
                    .outage
                    .as_ref()
                    .is_none_or(|old| since.is_some_and(|start| start > old.since))
                {
                    self.outage = Some(Outage {
                        since: since.unwrap_or_else(Instant::now),
                        unknown: None,
                    });
                }
            }
        }
    }

    fn answer(&mut self, unknown: Option<&str>) {
        if let Some(outage) = &mut self.outage {
            outage.unknown = unknown.map(str::to_owned);
        }
    }

    fn consider_fallback(&mut self) {
        if self.terminal.is_some()
            || self.issue.is_some()
            || self.next_fallback.is_some_and(|at| Instant::now() < at)
        {
            return;
        }
        if let Some(outage) = &self.outage {
            if let Some(reason) = outage
                .unknown
                .as_ref()
                .filter(|_| outage.since.elapsed() >= UNKNOWN_GRACE)
            {
                self.issue = Some(Issue::Unclassified(reason.clone()));
            }
        }
    }

    fn check_issue_pause(&self) -> Result<(), String> {
        if self.next_issue.is_some_and(|next| Instant::now() < next) {
            return Err("ckbus_issue_backoff".into());
        }
        Ok(())
    }

    /// Keep the pauses short until ck-bus answers for the first time.
    fn bus_is_starting(&mut self) {
        if self.lease.is_none() {
            self.issue_pause = self.issue_pause.min(STARTUP_PAUSE);
        }
    }

    fn reserve_issue(&mut self) -> Result<Instant, String> {
        self.check_issue_pause()?;
        let now = Instant::now();
        let pause = self.issue_pause.max(FIRST_ISSUE_PAUSE);
        self.issue_pause = (pause * 2).min(MAX_ISSUE_PAUSE);
        self.issue_retry_at = Some(now + pause);
        self.next_issue = self.issue_retry_at;
        Ok(now)
    }

    async fn issue_key(
        &mut self,
        route: &Arc<dyn CredentialProvider>,
        started: Instant,
    ) -> Result<Arc<LocalLease>, String> {
        let fallback =
            matches!(self.issue, Some(Issue::Unclassified(_))) && self.terminal.is_none();
        if let Some(Issue::Unclassified(reason)) = self.issue.as_ref().filter(|_| fallback) {
            tracing::warn!(%reason, "ck-mc: bus: issuing a fresh credential after an unresolved outage");
        }
        self.reserve_terminal_attempt();
        let answer = route.issue().await;
        if fallback
            && answer
                .as_ref()
                .err()
                .is_none_or(|error| refusal_class(error) != Some(RefusalClass::Transport))
        {
            // Only a reply uses the fallback interval. A transport failure
            // leaves the ordinary issue pause reserved before the RPC.
            self.next_fallback = Some(started + UNKNOWN_GRACE);
            self.next_issue = self.next_fallback;
        }
        match answer {
            Ok(credential) => {
                self.issue = None;
                self.renew_pause = None;
                self.dial_pause = None;
                self.answer(None);
                self.recovered();
                Ok(LocalLease::new(
                    route.clone(),
                    credential,
                    false,
                    Arc::default(),
                ))
            }
            Err(error) => {
                match refusal_class(&error) {
                    Some(RefusalClass::Terminal) => {
                        self.defer_terminal(&error, CredentialCall::Issue);
                    }
                    Some(RefusalClass::Retry | RefusalClass::Transport) => self.bus_is_starting(),
                    Some(RefusalClass::Fresh) | None => {}
                }
                Err(error.code().into())
            }
        }
    }
}
