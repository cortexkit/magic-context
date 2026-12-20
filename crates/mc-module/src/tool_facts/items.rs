use std::{collections::BTreeSet, ops::Range};

use cortexkit_role_tool_display::schema::{validate_code, validate_id};

use crate::tool_views::{
    detail::{Cut, ItemDetail, MemoryItem, NoteItem, SearchDetail},
    read::{MemoryFacts, NoteFacts},
    record::{Effect, ItemIds, Memory, Note, NoteFields, Outcome, Search},
    summary::{MemoryAction, NoteAction, SearchAction},
};

use super::{count, scalar_or_list, survived, Facts};

pub(crate) type MemoryResult = Facts<MemoryAction, Memory, ItemDetail<MemoryItem>>;
pub(crate) type NoteResult = Facts<NoteAction, Note, ItemDetail<NoteItem>>;
pub(crate) type SearchResult = Facts<SearchAction, Search, SearchDetail>;

pub(crate) enum ItemObservation {
    Memory(MemoryAction, Page<MemoryRow>),
    Note(NoteAction, Page<NoteRow>),
    Search(SearchResult),
}

impl ItemObservation {
    pub(super) fn retain_reply(&mut self, omitted: Option<&Range<usize>>) {
        match self {
            Self::Memory(_, page) => page.retain_reply(omitted),
            Self::Note(_, page) => page.retain_reply(omitted),
            // Search budgets whole rows itself before it emits a hit.
            Self::Search(_) => {}
        }
    }
}

pub(crate) fn search_error() -> SearchResult {
    Facts::new(
        Outcome::Error,
        None,
        Some(Effect::None),
        None,
        Search::default(),
        None,
    )
}

const DETAIL_ITEMS: usize = 200;

pub(crate) struct Page<T> {
    rows: Vec<Visible<T>>,
    lost: usize,
    omitted: usize,
    omitted_may_be_cut: bool,
    outcome: Outcome,
    effect: Effect,
    applied: Option<usize>,
}

struct Visible<T> {
    span: Range<usize>,
    id: i64,
    row: T,
    readable: bool,
}

impl<T> Page<T> {
    pub(crate) fn read() -> Self {
        Self {
            rows: Vec::new(),
            lost: 0,
            omitted: 0,
            omitted_may_be_cut: false,
            outcome: Outcome::Success,
            effect: Effect::None,
            applied: None,
        }
    }

    pub(crate) fn applied(applied: usize, requested: usize) -> Self {
        Self {
            outcome: match applied {
                0 => Outcome::Error,
                n if n < requested => Outcome::Partial,
                _ => Outcome::Success,
            },
            effect: if applied == 0 {
                Effect::None
            } else {
                Effect::Applied
            },
            applied: Some(applied),
            ..Self::read()
        }
    }

    pub(crate) fn error() -> Self {
        Self {
            outcome: Outcome::Error,
            ..Self::read()
        }
    }

    pub(crate) fn push(&mut self, span: Range<usize>, id: i64, row: T, readable: bool) {
        if self.rows.len() < DETAIL_ITEMS {
            self.rows.push(Visible {
                span,
                id,
                row,
                readable,
            });
        } else {
            // After this bound the answer can still report its applied count,
            // but no array may pretend to name the whole visible page.
            self.omitted += 1;
        }
    }

    pub(crate) fn retain_prefix(&mut self, end: usize) {
        self.retain_reply(Some(&(end..usize::MAX)));
    }

    pub(crate) fn lose_item(&mut self) {
        self.lost += 1;
    }

    pub(crate) fn retain_reply(&mut self, omitted: Option<&Range<usize>>) {
        let before = self.rows.len();
        self.rows.retain(|row| survived(&row.span, omitted));
        self.lost += before - self.rows.len();
        self.omitted_may_be_cut |= self.omitted > 0 && omitted.is_some();
    }

    fn ids(&self) -> ItemIds {
        let ids: Vec<_> = self.rows.iter().map(|row| row.id.to_string()).collect();
        let mut seen = BTreeSet::new();
        let read_ids: Vec<_> = ids.iter().filter(|id| seen.insert(*id)).cloned().collect();
        let valid = self.rows.iter().all(|row| row.id > 0);
        let complete = valid && self.omitted == 0;
        ItemIds {
            ids: complete.then(|| scalar_or_list(&ids)).flatten(),
            read_ids: (complete
                && self.lost == 0
                && read_ids.len() <= 50
                && self.rows.iter().all(|row| row.readable))
            .then(|| scalar_or_list(&read_ids))
            .flatten(),
        }
    }

    fn facts<A, F, D>(&self, action: A, fields: F, detail: Option<D>) -> Facts<A, F, D> {
        Facts::new(
            self.outcome,
            (!matches!(self.outcome, Outcome::Error)).then_some(action),
            Some(self.effect),
            count(self.applied.unwrap_or(self.rows.len() + self.omitted)),
            fields,
            detail,
        )
    }

    fn detail<U>(&self, project: impl Fn(&Visible<T>) -> U) -> Option<ItemDetail<U>> {
        let items: Vec<_> = self
            .rows
            .iter()
            .filter(|row| row.id > 0)
            .map(project)
            .collect();
        (!items.is_empty()).then(|| ItemDetail {
            items,
            cut: (self.omitted > 0).then(|| {
                Cut::new(
                    (!self.omitted_may_be_cut).then_some(self.omitted as u64),
                    None,
                )
            }),
        })
    }
}

pub(crate) struct MemoryRow {
    kind: MemoryRowKind,
    facts: MemoryFacts,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemoryRowKind {
    Ordinary,
    Survivor,
    Merged,
}

impl MemoryRow {
    pub(crate) fn new(kind: MemoryRowKind, category: &str, level: &str) -> Self {
        Self {
            kind,
            facts: MemoryFacts {
                category: validate_id(category).then(|| category.to_owned()),
                level: validate_code(level).then(|| level.to_owned()),
            },
        }
    }
}

impl Page<MemoryRow> {
    pub(crate) fn memory(&self, action: MemoryAction) -> MemoryResult {
        let mut fields = Memory {
            ids: self.ids(),
            ..Memory::default()
        };
        let mut categories = Vec::new();
        let mut levels = Vec::new();
        let mut merged = Vec::new();
        for item in &self.rows {
            let row = &item.row;
            for (value, values) in [
                (&row.facts.category, &mut categories),
                (&row.facts.level, &mut levels),
            ] {
                if let Some(value) = value.as_ref().filter(|value| !values.contains(*value)) {
                    values.push(value.clone());
                }
            }
            if item.id > 0 {
                match row.kind {
                    MemoryRowKind::Survivor => fields.fields.survivor = Some(item.id.to_string()),
                    MemoryRowKind::Merged => merged.push(item.id.to_string()),
                    MemoryRowKind::Ordinary => {}
                }
            }
        }
        if self.omitted == 0 {
            fields.fields.categories = scalar_or_list(&categories);
            fields.fields.levels = scalar_or_list(&levels);
            fields.fields.merged = scalar_or_list(&merged);
        }
        self.facts(
            action,
            fields,
            self.detail(|row| MemoryItem {
                id: row.id.to_string(),
                facts: row.row.facts.clone(),
            }),
        )
    }
}

pub(crate) struct NoteRow {
    facts: NoteFacts,
    age: Option<String>,
}

impl NoteRow {
    pub(crate) fn new(status: Option<&str>, age: Option<String>) -> Self {
        Self {
            facts: NoteFacts {
                status: status
                    .filter(|status| validate_code(status))
                    .map(str::to_owned),
            },
            age,
        }
    }
}

impl Page<NoteRow> {
    pub(crate) fn note(&self, action: NoteAction) -> NoteResult {
        let mut statuses = Vec::new();
        for row in &self.rows {
            if let Some(status) = row
                .row
                .facts
                .status
                .as_ref()
                .filter(|status| !statuses.contains(*status))
            {
                statuses.push(status.clone());
            }
        }
        let fields = Note {
            ids: self.ids(),
            fields: NoteFields {
                status: (self.omitted == 0)
                    .then(|| scalar_or_list(&statuses))
                    .flatten(),
            },
        };
        self.facts(
            action,
            fields,
            self.detail(|row| NoteItem {
                id: row.id.to_string(),
                facts: row.row.facts.clone(),
                age: row.row.age.clone(),
            }),
        )
    }
}
