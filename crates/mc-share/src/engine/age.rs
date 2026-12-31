use super::*;

impl Current {
    pub(super) fn aged(&self, now: i64) -> bool {
        now.saturating_sub(self.head.written_at) >= MAX_FILE_AGE
    }

    fn mail_due(&self, now: i64, mailbox: &Mailbox) -> bool {
        mailbox.created == self.head.created
            && mailbox.first <= self.head.at
            && mailbox
                .first_at
                .is_some_and(|first| now.saturating_sub(first) >= MAX_COVERED_MAIL_AGE)
    }
}

impl Engine {
    pub(super) async fn expire_mail(
        &mut self,
        hub: &mut impl Session,
        store: &mut impl Store,
        seal: &impl Seal,
        now: i64,
        view: &View,
        mailbox: &Mailbox,
    ) -> Result<bool, Interrupted> {
        let Some(current) = &view.current else {
            return Ok(false);
        };
        if !current.mail_due(now, mailbox) {
            return Ok(false);
        }
        let checked = self.check(hub, store, seal, now, true).await?;
        let state = store.state()?;
        if checked.token == view.token
            && current.mail_due(now, &checked.mailbox)
            && state.line.as_deref() == Some(&current.head.line)
            && state.recovery.is_none()
            && !state.damaged_file
        {
            if read::all_parts_present(hub, &current.file).await? {
                // A successor covers at least the mailbox prefix through head.at.
                // The session fences reuse of those numbers on a different hub.
                hub.purge_mailbox(current.head.at).await?;
            } else {
                self.check_now();
            }
        }
        self.view = Some(checked);
        Ok(true)
    }

    pub(super) async fn clear_aged(
        &mut self,
        hub: &mut impl Session,
        store: &mut impl Store,
        seal: &(impl Seal + Sync),
        now: i64,
        view: &View,
        mailbox: &Mailbox,
    ) -> Result<bool, Interrupted> {
        let Some(current) = &view.current else {
            return Ok(false);
        };
        if !current.aged(now) || current.head.created != mailbox.created {
            return Ok(false);
        }
        // Keep the list from before the conditional head write. A listed
        // upload cannot be installed after that write; later uploads are not listed.
        let purge: Vec<_> = hub
            .list_parts()
            .await?
            .into_iter()
            .filter(|name| name.file != current.file.file)
            .collect();
        if purge.is_empty() && current.head.previous.is_none() {
            return Ok(false);
        }

        // Open the current parts before removing recovery copies. A part can
        // be present but unreadable.
        let checked = self.check(hub, store, seal, now, true).await?;
        let state = store.state()?;
        let safe = checked.token == view.token
            && checked.mailbox.created == current.head.created
            && checked.mailbox.last == mailbox.last
            && state.line.as_deref() == Some(&current.head.line)
            && state.recovery.is_none()
            && !state.damaged_file;
        self.view = Some(checked);
        if !safe {
            return Ok(true);
        }
        match hub.clear_previous(current.stored.number, seal).await? {
            Published::Accepted(_) => {
                for name in purge {
                    hub.purge_part(&name).await?;
                }
            }
            Published::Conflict => {}
            Published::Full => return Err(Interrupted::Retry),
        }
        self.check_now();
        Ok(true)
    }
}
