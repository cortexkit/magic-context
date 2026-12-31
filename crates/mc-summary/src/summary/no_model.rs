//! Why a chat's summary has no model, in the words the person reads.
//!
//! Routing refuses a summary for reasons only a person can change, such as a
//! key the settings keep out of background work. Without the reason, the app
//! can say no more than that a summary failed, and trying again never helps.

use cortexkit_role_routing::errors::{NoRouteReason, RefusalCode};
use serde_json::{json, Value};

use crate::causes;
use crate::routing::RouteError;

/// The longest message an app is given, in characters, the "…" of a cut one
/// included.
const MAX_MESSAGE_CHARS: usize = 300;

/// The id of AI Model Routing, under which apps look up its causes.
const ROUTING: &str = "striatum";

/// Routing found no model for a summary. The summarizer's saved status keeps
/// it until a later run ends otherwise.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NoModel {
    /// Routing's own sentence. Absent when it sent none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    /// The summarizer's timed wait is the one this refusal named. A second
    /// turn that is still running can replace that wait with one of its own,
    /// for an account or a full runner, which this refusal doesn't explain.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waits: bool,
    /// Routing's reasons as codes, which an app says in the person's language.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    causes: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    app: Option<Box<AppHold>>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct AppHold {
    harness: String,
    code: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    retry_reported: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    wake_on_setup: bool,
}

impl NoModel {
    /// What `error` says about a missing model; `None` when it says something
    /// else.
    ///
    /// Of routing's refusals only `no_route` counts, with these reasons:
    /// `no_available_model`, `harness_unavailable`, `missing_capability`,
    /// `context_too_small`, `all_inadequate` and `project_settings`. Each is
    /// about which models there are and what they may be used for, so it lasts
    /// until someone changes that, even when routing names a time to ask again.
    /// `quota_or_cooldown`, `accounts_blocked` and `concurrency_full` end by
    /// themselves. `none_without_extra_cost` belongs to the spending hold,
    /// not the chat's ordinary model availability. A reason newer than the
    /// routing crate counts when routing names no time at which it ends; a
    /// refusal without a reason says too little to count.
    ///
    /// Every other code is left out: routing that is still starting, a
    /// withdrawn model list, a request routing calls invalid, and the codes
    /// this module makes up when routing can't be reached, whose messages are
    /// internal error texts.
    pub fn of_refusal(error: &RouteError) -> Option<Self> {
        if RefusalCode::parse(&error.code) != RefusalCode::NoRoute {
            return None;
        }
        let detail = error.detail.as_ref()?;
        let lasts = match NoRouteReason::parse(detail.get("reason")?.as_str()?) {
            NoRouteReason::NoAvailableModel
            | NoRouteReason::HarnessUnavailable
            | NoRouteReason::MissingCapability
            | NoRouteReason::ContextTooSmall
            | NoRouteReason::AllInadequate
            | NoRouteReason::ProjectSettings => true,
            NoRouteReason::QuotaOrCooldown
            | NoRouteReason::AccountsBlocked
            | NoRouteReason::ConcurrencyFull
            | NoRouteReason::NoneWithoutExtraCost => false,
            _ => detail.get("reset_at_ms").and_then(Value::as_u64).is_none(),
        };
        lasts.then(|| Self {
            message: one_line(&error.message),
            waits: false,
            causes: causes::passed_on(detail, ROUTING),
            app: None,
        })
    }

    pub(super) fn own_app(harness: &str, code: &str, message: &str, retry_reported: bool) -> Self {
        Self {
            message: one_line(message),
            waits: true,
            causes: Vec::new(),
            app: Some(Box::new(AppHold {
                harness: harness.to_owned(),
                code: code.to_owned(),
                retry_reported,
                wake_on_setup: false,
            })),
        }
    }

    pub(super) fn own_app_harness(&self) -> Option<&str> {
        Some(&self.app.as_ref()?.harness)
    }

    pub(super) fn app_retry_reported(&self) -> bool {
        self.app.as_ref().is_some_and(|app| app.retry_reported)
    }

    pub(super) fn wake_on_app_setup(&self) -> bool {
        self.app.as_ref().is_some_and(|app| app.wake_on_setup)
    }

    pub(super) fn allow_app_setup_wake(&mut self) {
        if let Some(app) = &mut self.app {
            app.wake_on_setup = true;
        }
    }

    pub(super) fn own_app_message(&self) -> Option<&str> {
        self.own_app_harness()?;
        self.message.as_deref()
    }

    /// The `cause` member of the summarizer's row.
    pub fn cause(&self) -> Value {
        let mut cause =
            json!({"code": self.app.as_ref().map_or("no_model", |app| app.code.as_str())});
        if let Some(message) = &self.message {
            cause["message"] = json!(message);
        }
        cause["causes"] = causes::of_row(causes::summary_without_model(), &self.causes);
        cause
    }
}

/// `text` as one line that an app can show as it is, or `None` when nothing
/// of it is left. Characters that change the writing direction would reorder
/// the app's own text around the message.
fn one_line(text: &str) -> Option<String> {
    let shown = |c: &char| {
        !c.is_control()
            && !matches!(
                c,
                '\u{061c}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
            )
    };
    // Line breaks and tabs separate words, so they become a space first.
    let line = text
        .split_whitespace()
        .map(|word| word.chars().filter(shown).collect::<String>())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= MAX_MESSAGE_CHARS {
        return Some(line);
    }
    let cut: String = line.chars().take(MAX_MESSAGE_CHARS - 1).collect();
    Some(format!("{}…", cut.trim_end()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(code: &str, message: &str, detail: Value) -> RouteError {
        RouteError {
            code: code.into(),
            message: message.into(),
            detail: Some(detail),
        }
    }

    fn message(text: &str) -> Option<String> {
        NoModel::of_refusal(&refusal(
            "no_route",
            text,
            json!({"reason": "no_available_model"}),
        ))
        .unwrap()
        .message
    }

    #[test]
    fn only_a_missing_model_that_waiting_does_not_bring_back_is_a_cause() {
        let lasting = [
            "no_available_model",
            "harness_unavailable",
            "missing_capability",
            "context_too_small",
            "all_inadequate",
            "project_settings",
        ];
        let not_causes = [
            "quota_or_cooldown",
            "accounts_blocked",
            "concurrency_full",
            "none_without_extra_cost",
        ];
        for reason in NoRouteReason::KNOWN {
            assert!(
                lasting.contains(reason) != not_causes.contains(reason),
                "{reason} is not decided"
            );
        }
        for (reasons, counts) in [(&lasting[..], true), (&not_causes[..], false)] {
            for reason in reasons {
                for detail in [
                    json!({"reason": reason}),
                    json!({"reason": reason, "reset_at_ms": 5}),
                ] {
                    assert_eq!(
                        NoModel::of_refusal(&refusal("no_route", "m", detail)).is_some(),
                        counts,
                        "{reason}"
                    );
                }
            }
        }
        for (detail, counts) in [
            (json!({"reason": "newer_reason"}), true),
            (json!({"reason": "newer_reason", "reset_at_ms": 5}), false),
            (json!({"reset_at_ms": 5}), false),
            (json!({"reason": 1}), false),
            (json!({}), false),
            (Value::Null, false),
        ] {
            assert_eq!(
                NoModel::of_refusal(&refusal("no_route", "m", detail.clone())).is_some(),
                counts,
                "{detail}"
            );
        }
        for code in [
            "routing_unavailable",
            "routing_ambiguous",
            "routing_not_ready",
            "catalog_withdrawn",
            "unknown_consumer",
            "invalid_requirements",
        ] {
            let error = refusal(code, "m", json!({"reason": "no_available_model"}));
            assert_eq!(NoModel::of_refusal(&error), None, "{code}");
        }
    }

    #[test]
    fn a_run_that_ended_while_its_chat_was_stopped_still_names_the_refusal() {
        use crate::summary::run::SummaryError;

        let error = refusal("no_route", "m", json!({"reason": "no_available_model"}));
        let refusal = NoModel::of_refusal(&error).unwrap();
        let stopped = SummaryError::SessionStopped(Box::new(SummaryError::NoModel {
            error: error.to_string(),
            refusal: refusal.clone(),
        }));
        assert_eq!(stopped.no_model(), Some(&refusal));
    }

    #[test]
    fn a_long_message_is_cut_at_300_characters_and_never_inside_one() {
        // Three bytes a character: a cut by bytes would keep 100 of them, or
        // split one.
        let cut = message(&"語".repeat(400)).unwrap();
        assert_eq!(cut.chars().count(), 300);
        assert_eq!(cut, format!("{}…", "語".repeat(299)));
        let full = "語".repeat(300);
        assert_eq!(message(&full), Some(full));
        let spaced = format!("{} {}", "a".repeat(298), "b".repeat(9));
        assert_eq!(message(&spaced), Some(format!("{}…", "a".repeat(298))));
    }

    #[test]
    fn a_message_is_one_line_without_control_or_direction_characters() {
        assert_eq!(
            message("  first\r\n\tsecond\u{2028}third\u{0} \u{1b}[1mfo\u{7}urth\u{202e}\u{2066}\u{200f}! "),
            Some("first second third [1mfourth!".into())
        );
        for empty in ["", " \n ", "\u{202e} \u{0}"] {
            assert_eq!(message(empty), None, "{empty:?}");
        }
    }
}
