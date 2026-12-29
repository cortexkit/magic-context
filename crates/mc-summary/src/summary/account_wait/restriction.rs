use super::*;
use crate::context_db::ContextDb;

impl<'a> Reselect<'a> {
    /// Read the restriction at the point work is about to select, not while
    /// a session handles notices. A failed read cannot authorize paid work.
    pub async fn start<C: Router + RunnerClient>(
        client: &C,
        work: Option<(&'a ContextDb, WorkKey)>,
        send: SendKind,
        runner: Option<&SessionRef>,
        ask_now: bool,
        deadline: Instant,
    ) -> Result<Self, AccountWait> {
        if client.own_app_harness().is_some() {
            // A previous managed run's spending restriction doesn't apply to
            // a question paid for by a person's own app.
            return Ok(Self::default());
        }
        let mut reselect = Self {
            work,
            ..Self::default()
        };
        let Some((db, key)) = &reselect.work else {
            return Ok(reselect);
        };
        let now = now_ms();
        let Some(mut record) = key
            .get(db)
            .map_err(|_| AccountWait::of_reached(None, send, now))?
        else {
            return Ok(reselect);
        };
        let wait = || saved_wait(&record.limit, send, now);
        if expired(&record.limit, now) {
            key.remove(db).map_err(|_| wait())?;
            return Ok(reselect);
        }
        if ask_now
            || record
                .asked_at_ms
                .is_none_or(|last| now >= last.saturating_add(SPEND_LIMIT_RETRY_MS))
        {
            // A timeout or a restart during the call still counts as a question.
            record.asked_at_ms = Some(now);
            key.save(db, &record, now).map_err(|_| wait())?;
            if timeout_at(deadline, client.spend_limit_status())
                .await
                .is_ok_and(|status| status.releases(&record.limit))
            {
                key.remove(db).map_err(|_| wait())?;
                return Ok(reselect);
            }
        }
        let wait = wait();
        match support(client, runner, deadline).await {
            Some(false) => (),
            Some(true) => reselect.covered = Some(wait),
            None => return Err(wait),
        }
        Ok(reselect)
    }
}

pub(super) fn expired(limit: &Limit, now_ms: i64) -> bool {
    u64::try_from(now_ms).is_ok_and(|now| limit.resets_at_ms <= now)
}

fn saved_wait(limit: &Limit, send: SendKind, now_ms: i64) -> AccountWait {
    let mut wait = AccountWait::of_reached(None, send, now_ms);
    let reset = i64::try_from(limit.resets_at_ms).unwrap_or(i64::MAX);
    wait.until_ms = wait.until_ms.min(reset);
    wait.spend_limit
        .as_mut()
        .expect("spending wait")
        .hold
        .ends_ms = reset;
    wait
}

pub(super) async fn support<C: Router + RunnerClient>(
    client: &C,
    runner: Option<&SessionRef>,
    deadline: Instant,
) -> Option<bool> {
    let routing = timeout_at(deadline, client.cost_nothing_extra());
    let runner = timeout_at(deadline, async {
        match runner {
            Some(runner) => client.decision_accounts_only(runner).await,
            // Nightly work can only check the runner once it knows the route.
            None => Some(true),
        }
    });
    let (routing, runner) = tokio::join!(routing, runner);
    match (routing.ok().flatten(), runner.ok().flatten()) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}
