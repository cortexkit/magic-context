use cortexkit_role_tool_display::FieldKind;
use serde::Serialize;

// Serde and RecordSchema must agree on every extension's on-wire name.
macro_rules! extensions {
    ($name:ident $(<$action:ident>)? {
        $($key:ident: $member:ident: $ty:ty = $wire:literal => $kind:ident),* $(,)?
    }) => {
        #[derive(Debug, Clone, Serialize)]
        pub(crate) struct $name $(<$action>)? {
            $(#[serde(rename = $wire, skip_serializing_if = "Option::is_none")]
            pub(crate) $member: Option<$ty>,)*
        }

        impl $(<$action>)? $name $(<$action>)? {
            $(pub(crate) const $key: &str = $wire;)*
            pub(super) const FIELDS: &'static [(&'static str, FieldKind)] = &[
                $((Self::$key, FieldKind::$kind),)*
            ];
        }

        impl $(<$action>)? Default for $name $(<$action>)? {
            fn default() -> Self {
                Self { $($member: None,)* }
            }
        }
    };
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Success,
    Partial,
    Error,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Effect {
    None,
    Applied,
    Noop,
    Replayed,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReduceSkipReason {
    ProtectedNotice,
    ProtectedFile,
    ProviderFraming,
    BeforeCut,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum ScalarOrList<T> {
    Scalar(T),
    List(Vec<T>),
}

extensions!(Common<A> {
    ACTION: action: A = "action" => Code,
    EFFECT: effect: Effect = "effect" => Code,
    COUNT: count: i64 = "count" => Integer,
});

// The same label field can be sent at search admission and with the record.
extensions!(Label {
    LABEL: label: String = "label" => Label,
});

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Record<A, F> {
    #[serde(rename = "durationMs")]
    pub(crate) duration_ms: i64,
    pub(crate) outcome: Outcome,
    #[serde(flatten)]
    pub(crate) common: Common<A>,
    #[serde(flatten)]
    pub(crate) label: Label,
    #[serde(flatten)]
    pub(crate) fields: F,
}

extensions!(Ranges {
    RANGES: ranges: ScalarOrList<String> = "ranges" => Id,
});

extensions!(ReduceFields {
    SELF_COUNT: self_count: i64 = "selfCount" => Integer,
    SKIPPED: skipped: i64 = "skipped" => Integer,
    SKIP_REASONS: skip_reasons: ScalarOrList<ReduceSkipReason> = "skipReasons" => Code,
});

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct Reduce {
    #[serde(flatten)]
    pub(crate) ranges: Ranges,
    #[serde(flatten)]
    pub(crate) fields: ReduceFields,
}

extensions!(KeepFields {
    NOT_FOUND: not_found: i64 = "notFound" => Integer,
    OVER_LIMIT: over_limit: i64 = "overLimit" => Integer,
});

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct Keep {
    #[serde(flatten)]
    pub(crate) ranges: Ranges,
    #[serde(flatten)]
    pub(crate) fields: KeepFields,
}

extensions!(ExpandSelector {
    TAG: tag: i64 = "tag" => Integer,
    FROM_MESSAGE: from_message: i64 = "fromMessage" => Integer,
    TO_MESSAGE: to_message: i64 = "toMessage" => Integer,
});

extensions!(ExpandPage {
    FIRST_MESSAGE: first_message: i64 = "firstMessage" => Integer,
    LAST_MESSAGE: last_message: i64 = "lastMessage" => Integer,
    RETURNED: returned: i64 = "returned" => Integer,
    OFFSET: offset: i64 = "offset" => Integer,
    MORE: more: bool = "more" => Boolean,
    CUT: cut: bool = "cut" => Boolean,
    UNSENT: unsent: bool = "unsent" => Boolean,
});

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct Expand {
    #[serde(flatten)]
    pub(crate) selector: ExpandSelector,
    #[serde(flatten)]
    pub(crate) page: ExpandPage,
}

extensions!(Search {
    SHOWN: shown: i64 = "shown" => Integer,
    TOTAL: total: i64 = "total" => Integer,
    HIDDEN_VISIBLE: hidden_visible: i64 = "hiddenVisible" => Integer,
});

extensions!(ItemIds {
    IDS: ids: ScalarOrList<String> = "ids" => Id,
    READ_IDS: read_ids: ScalarOrList<String> = "readIds" => Id,
});

extensions!(MemoryFields {
    CATEGORIES: categories: ScalarOrList<String> = "categories" => Id,
    LEVELS: levels: ScalarOrList<String> = "levels" => Code,
    SURVIVOR: survivor: String = "survivor" => Id,
    MERGED: merged: ScalarOrList<String> = "merged" => Id,
    ARCHIVE_REASON: archive_reason: String = "archiveReason" => Label,
});

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct Memory {
    #[serde(flatten)]
    pub(crate) ids: ItemIds,
    #[serde(flatten)]
    pub(crate) fields: MemoryFields,
}

extensions!(NoteFields {
    STATUS: status: ScalarOrList<String> = "status" => Code,
});

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct Note {
    #[serde(flatten)]
    pub(crate) ids: ItemIds,
    #[serde(flatten)]
    pub(crate) fields: NoteFields,
}
