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
const UNKNOWN_GRACE: Duration = Duration::from_secs(120);

#[derive(Default)]
struct Auth {
    nats_refused: bool,
    sign_error: Option<CredentialError>,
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
        self.auth.lock().unwrap().nats_refused = true;
    }

    pub(super) fn record_sign(&self, error: Option<CredentialError>) {
        if let Some(refusal) = error.as_ref().filter(|error| {
            matches!(
                refusal_class(error),
                Some(RefusalClass::Fresh | RefusalClass::Terminal)
            )
        }) {
            let mut slot = self.key_refusal.lock().unwrap();
            if slot.as_ref().and_then(refusal_class) != Some(RefusalClass::Terminal) {
                *slot = Some(refusal.clone());
            }
        }
        self.auth.lock().unwrap().sign_error = error;
    }

    pub(super) fn auth_failed(&self) -> bool {
        self.blocked_sign().is_some()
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

    fn nats_refused(&self) -> bool {
        self.auth.lock().unwrap().nats_refused
    }
}

enum Issue {
    Startup,
    Refusal,
    Unclassified(String),
}

/// One owner serializes both the credential calls and the dial. Keep the
/// current key even when no socket can be installed. Once replacement is
/// required, only the issue RPC runs until it succeeds or is terminally refused.
#[derive(Default)]
pub(super) struct LeaseOwner {
    lease: Option<Arc<LocalLease>>,
    issue: Option<Issue>,
    next_issue: Option<Instant>,
    issue_pause: Duration,
    unknown_since: Option<Instant>,
    terminal: Option<CredentialError>,
}

impl LeaseOwner {
    pub(super) async fn open<T, F: Future<Output = Result<T, String>>>(
        &mut self,
        provider: impl Future<Output = Result<Arc<dyn CredentialProvider>, String>>,
        dial: impl Fn(Arc<LocalLease>) -> F,
    ) -> Result<T, String> {
        if let Some(error) = &self.terminal {
            return Err(error.code().into());
        }
        if self.lease.is_none() {
            self.issue.get_or_insert(Issue::Startup);
        }
        if self.issue.is_some() {
            self.check_issue_pause()?;
        }
        let route = match &self.lease {
            Some(lease) => lease.route.clone(),
            None => provider.await?,
        };
        loop {
            let next = if self.issue.is_some() {
                self.issue_key(&route).await?
            } else {
                let previous = self.lease.as_ref().unwrap().clone();
                match self.next_lease(&previous).await {
                    Ok(next) => next,
                    Err(_) if self.issue.is_some() => continue,
                    Err(error) => return Err(error),
                }
            };
            // Save a successful issue or renewal before attempting the dial.
            // Neither a dial failure nor cancellation loses the credential.
            self.lease = Some(next.clone());
            match dial(next.clone()).await {
                Ok(connected) => {
                    self.unknown_since = None;
                    self.issue_pause = Duration::ZERO;
                    self.next_issue = None;
                    return Ok(connected);
                }
                Err(error) => {
                    if let Some(refusal) = next.sign_error() {
                        self.observe(&refusal);
                    } else if next.nats_refused() && next.renewed {
                        self.unclassified("nats_refused_renewed_credential");
                    } else if !next.nats_refused() {
                        self.unknown_since = None;
                    }
                    if self.issue.is_none() || self.terminal.is_some() {
                        return Err(error);
                    }
                }
            }
        }
    }

    async fn next_lease(&mut self, lease: &LocalLease) -> Result<Arc<LocalLease>, String> {
        if let Some(error) = lease.sign_error() {
            match refusal_class(&error) {
                Some(RefusalClass::Fresh | RefusalClass::Terminal) => {
                    self.observe(&error);
                    return Err(error.code().into());
                }
                None => {
                    self.unknown_since.get_or_insert_with(Instant::now);
                }
                _ => {}
            }
        }
        let mut credential = lease.credential.lock().unwrap().clone();
        let renew = lease.nats_refused() || lease.needs_renewal();
        if renew {
            match lease.route.renewal(&credential).await {
                Ok(renewal) => credential.apply(renewal)?,
                Err(error) => {
                    self.observe(&error);
                    if matches!(
                        refusal_class(&error),
                        Some(RefusalClass::Fresh | RefusalClass::Terminal)
                    ) {
                        lease.record_sign(Some(error.clone()));
                    }
                    return Err(error.code().into());
                }
            }
        }
        Ok(LocalLease::new(
            lease.route.clone(),
            credential,
            renew,
            lease.key_refusal.clone(),
        ))
    }

    fn observe(&mut self, error: &CredentialError) {
        match refusal_class(error) {
            Some(RefusalClass::Fresh) => {
                self.issue = Some(Issue::Refusal);
                self.unknown_since = None;
            }
            Some(RefusalClass::Terminal) => self.stop(error),
            Some(RefusalClass::Retry | RefusalClass::Transport) => self.unknown_since = None,
            None => self.unclassified(error.code()),
        }
    }

    fn stop(&mut self, error: &CredentialError) {
        if self.terminal.as_ref() != Some(error) {
            tracing::error!(
                code = error.code(),
                "ck-mc: bus: credential maintenance refused"
            );
        }
        if let Some(lease) = &self.lease {
            lease.record_sign(Some(error.clone()));
        }
        self.terminal = Some(error.clone());
    }

    fn unclassified(&mut self, reason: &str) {
        let since = self.unknown_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= UNKNOWN_GRACE {
            self.issue = Some(Issue::Unclassified(reason.into()));
        }
    }

    fn check_issue_pause(&self) -> Result<(), String> {
        if self.next_issue.is_some_and(|next| Instant::now() < next) {
            return Err("ckbus_issue_backoff".into());
        }
        Ok(())
    }

    async fn issue_key(
        &mut self,
        route: &Arc<dyn CredentialProvider>,
    ) -> Result<Arc<LocalLease>, String> {
        self.check_issue_pause()?;
        let now = Instant::now();
        let pause = self.issue_pause.max(FIRST_ISSUE_PAUSE);
        self.issue_pause = (pause * 2).min(MAX_ISSUE_PAUSE);
        if let Some(Issue::Unclassified(reason)) = &self.issue {
            tracing::warn!(%reason, "ck-mc: bus: issuing a fresh credential after an unresolved outage");
            self.unknown_since = Some(now);
            self.next_issue = Some(now + UNKNOWN_GRACE);
        } else {
            self.next_issue = Some(now + pause);
        }
        match route.issue().await {
            Ok(credential) => {
                self.issue = None;
                Ok(LocalLease::new(
                    route.clone(),
                    credential,
                    false,
                    Arc::default(),
                ))
            }
            Err(error) => {
                if refusal_class(&error) == Some(RefusalClass::Terminal) {
                    self.stop(&error);
                }
                Err(error.code().into())
            }
        }
    }
}
