//! Which open proposals a list offers an agent.
//!
//! Different nights can judge the same memories differently: one proposes to
//! merge A into B, a later one to merge B into A. Both stay open, but only one
//! of them can be accepted. A list offers only proposals that can all be
//! accepted, in any order. Of two that can't, it offers the one from the newer
//! review. The other stays open and is only held back: nothing is stored about
//! it, so the next list offers it as soon as the newer one no longer stands in
//! its way. Accepting it by its number works all the same.

use rusqlite::Connection;

use super::gate::Kind;
use super::proposals::{self, Access, Answerable, Outdated, Policy, Proposal};
use super::siblings;

pub(super) struct Candidate {
    pub(super) proposal: Proposal,
    pub(super) checked: Answerable,
}

pub(super) struct Offers {
    pub(super) offered: Vec<Candidate>,
    /// Numbers of the proposals that contradict an offered one.
    pub(super) held_back: Vec<i64>,
    /// Outdated proposals that would have held others back. They are neither
    /// offered nor held back; whoever may write can close them.
    pub(super) outdated: Vec<(Proposal, Outdated)>,
}

/// What accepting a proposal does to the memories it names.
struct Effect {
    /// The memory it archives.
    removes: Option<i64>,
    /// The memory that stays and gets a new revision.
    writes: Option<i64>,
    /// Whether that memory still says the same afterwards, though it may end
    /// later. Then every other proposal about it stays open (see
    /// [`siblings`]).
    keeps_text: bool,
    /// The keeper run it is from, if a receipt still names it.
    run: Option<String>,
}

impl Effect {
    fn of(conn: &Connection, candidate: &Candidate) -> rusqlite::Result<Self> {
        let verdict = &candidate.checked.verdict;
        let memory = candidate.proposal.memory;
        let (removes, writes) = match verdict.kind {
            Kind::Merge => (Some(memory), verdict.into),
            Kind::Retire => (Some(memory), None),
            _ => (None, Some(memory)),
        };
        Ok(Self {
            removes,
            writes,
            keeps_text: verdict.is_plain_merge(),
            run: siblings::proposed_by(conn, memory)?,
        })
    }

    /// Whether accepting one of the two would close the other, or leave it
    /// with a memory that is gone. Proposals of one run about the same
    /// surviving memory were judged together, so accepting one leaves the
    /// others open, except those that would remove that memory.
    fn contradicts(&self, other: &Self) -> bool {
        let removes_kept = |a: &Self, b: &Self| a.removes.is_some() && a.removes == b.writes;
        if removes_kept(self, other) || removes_kept(other, self) {
            return true;
        }
        let one_run = self.run.is_some() && self.run == other.run;
        self.writes.is_some()
            && self.writes == other.writes
            && !one_run
            && !(self.keeps_text && other.keeps_text)
    }
}

/// The project's open proposals, newest first, that an answer could act on and
/// that don't contradict each other. A proposal nobody could accept holds
/// nothing back. Without `access` no session's rights are checked, which is
/// for a list that isn't made for one session.
pub(super) fn choose(
    conn: &Connection,
    project: &str,
    policy: &Policy<'_>,
    access: Option<Access<'_>>,
) -> rusqlite::Result<Offers> {
    let mut candidates = Vec::new();
    for proposal in proposals::all_open(conn, project, access.map(|access| access.reader))? {
        if let Ok(checked) = proposals::answerable(conn, project, &proposal, policy.now, access)? {
            let candidate = Candidate { proposal, checked };
            let effect = Effect::of(conn, &candidate)?;
            candidates.push((candidate, effect));
        }
    }
    // A higher number is a later review.
    candidates.sort_by_key(|(candidate, _)| std::cmp::Reverse(candidate.proposal.number));
    let mut kept: Vec<Effect> = Vec::new();
    let mut offers = Offers {
        offered: Vec::new(),
        held_back: Vec::new(),
        outdated: Vec::new(),
    };
    let mut candidates = candidates.into_iter();
    while let Some((candidate, effect)) = candidates.next() {
        if kept.iter().any(|newer| newer.contradicts(&effect)) {
            offers.held_back.push(candidate.proposal.number);
            continue;
        }
        // Looking for outdated proposals reads files, so do it here only for
        // the few that are about to hold an older one back.
        let blocks = candidates
            .as_slice()
            .iter()
            .any(|(_, older)| effect.contradicts(older));
        if let Some(why) = blocks
            .then(|| outdated(&candidate.checked, policy))
            .flatten()
        {
            offers.outdated.push((candidate.proposal, why));
            continue;
        }
        kept.push(effect);
        offers.offered.push(candidate);
    }
    Ok(offers)
}

/// Whether the proposal can no longer be accepted. `accept` closes a proposal
/// when the project's branches can't be read, because it can't prove the
/// evidence still holds. A list still offers it: otherwise one failed look at
/// the repository would close a whole page of proposals nobody answered.
pub(super) fn outdated(checked: &Answerable, policy: &Policy<'_>) -> Option<Outdated> {
    checked
        .outdated(policy)
        .filter(|why| *why != Outdated::WatchedFile || policy.lines.is_some())
}

#[cfg(test)]
#[path = "offers_tests.rs"]
mod tests;
