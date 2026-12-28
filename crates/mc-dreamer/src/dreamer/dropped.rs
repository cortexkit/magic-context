use serde::{Deserialize, Serialize};

/// Why a proposal was not applied, independently of its diagnostic text.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Changed,
    Gone,
    Protected,
    NotCovered,
    Unproven,
    LosesMeaning,
    Duplicate,
    NothingToDo,
    Unreadable,
    NoUndo,
    Deferred,
    UnsuitableText,
}

impl Kind {
    pub(crate) fn summary(self) -> &'static str {
        match self {
            Self::Changed => "It changed after the dreamer read it.",
            Self::Gone => "It is no longer an active memory here.",
            Self::Protected => "It is protected, so the dreamer never changes it.",
            Self::NotCovered => "This task does not handle memories of this kind.",
            Self::Unproven => "The dreamer did not have enough evidence for the change.",
            Self::LosesMeaning => "The new text would have dropped or reversed part of the memory.",
            Self::Duplicate => "The new text would repeat another memory.",
            Self::NothingToDo => "Nothing needed to change.",
            Self::Unreadable => "The dreamer's proposal was incomplete or could not be read.",
            Self::NoUndo => "The change could not be recorded for undo, so it was not made.",
            Self::Deferred => {
                "The model provider refused the request. The dreamer tries again later."
            }
            Self::UnsuitableText => "The new text did not follow the writing rules.",
        }
    }

    pub(super) fn reason(self, text: impl Into<String>) -> Dropped {
        Dropped::Classified {
            kind: self,
            text: text.into(),
        }
    }
}

/// Older runs and reasons without a matching kind keep their bare-string form.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Dropped {
    Classified { kind: Kind, text: String },
    Text(String),
}

impl Dropped {
    pub(super) fn unclassified(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    pub(crate) fn text(&self) -> &str {
        match self {
            Self::Classified { text, .. } | Self::Text(text) => text,
        }
    }

    pub(crate) fn kind(&self) -> Option<Kind> {
        match self {
            Self::Classified { kind, .. } => Some(*kind),
            Self::Text(_) => None,
        }
    }

    pub(super) fn map_text(self, f: impl FnOnce(String) -> String) -> Self {
        match self {
            Self::Classified { kind, text } => kind.reason(f(text)),
            Self::Text(text) => Self::Text(f(text)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_names_and_summaries_match_the_app_contract() {
        for (kind, name, summary) in [
            (
                Kind::Changed,
                "changed",
                "It changed after the dreamer read it.",
            ),
            (Kind::Gone, "gone", "It is no longer an active memory here."),
            (
                Kind::Protected,
                "protected",
                "It is protected, so the dreamer never changes it.",
            ),
            (
                Kind::NotCovered,
                "not_covered",
                "This task does not handle memories of this kind.",
            ),
            (
                Kind::Unproven,
                "unproven",
                "The dreamer did not have enough evidence for the change.",
            ),
            (
                Kind::LosesMeaning,
                "loses_meaning",
                "The new text would have dropped or reversed part of the memory.",
            ),
            (
                Kind::Duplicate,
                "duplicate",
                "The new text would repeat another memory.",
            ),
            (
                Kind::NothingToDo,
                "nothing_to_do",
                "Nothing needed to change.",
            ),
            (
                Kind::Unreadable,
                "unreadable",
                "The dreamer's proposal was incomplete or could not be read.",
            ),
            (
                Kind::NoUndo,
                "no_undo",
                "The change could not be recorded for undo, so it was not made.",
            ),
            (
                Kind::Deferred,
                "deferred",
                "The model provider refused the request. The dreamer tries again later.",
            ),
            (
                Kind::UnsuitableText,
                "unsuitable_text",
                "The new text did not follow the writing rules.",
            ),
        ] {
            assert!(!kind.summary().is_empty());
            assert_eq!(kind.summary(), summary);
            let encoded = serde_json::to_value(kind).unwrap();
            assert_eq!(encoded, name);
            assert_eq!(serde_json::from_value::<Kind>(encoded).unwrap(), kind);
        }
    }
}
