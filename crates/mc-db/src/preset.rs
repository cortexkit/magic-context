//! The features each preset enables and the session kind recorded for archive readers.

/// Values stored in `session_meta.is_subagent`. The column keeps its historical
/// name so the store needs no migration. A clean-slate chat is never indexed,
/// embedded or read by the dreamer.
#[repr(i64)]
pub enum HistorySource {
    Primary = 0,
    Subagent = 1,
    CleanSlate = 2,
}

impl HistorySource {
    pub const fn column_value(self) -> i64 {
        self as i64
    }

    /// Correlated predicate for a query on session-owned rows, using its SQL alias.
    pub fn is_clean_slate(alias: &str) -> String {
        let value = Self::CleanSlate.column_value();
        format!(
            "EXISTS (SELECT 1 FROM session_meta clean_slate
             WHERE clean_slate.harness = {alias}.harness
               AND clean_slate.session_id = {alias}.session_id AND clean_slate.is_subagent = {value})"
        )
    }
}

/// The features a session has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Features {
    /// Summaries of older history, rendered as messages at the start of the
    /// request in place of the messages they cover. A session with a summarizer rebuilds when a summary lands or
    /// the request's prefix changes anyway; one without rebuilds on every execute pass,
    /// because nothing else will ever make room.
    pub summarizer: bool,
    /// The session's first message is its task, and is never dropped, not
    /// even when the model asks for it.
    pub keep_first_message: bool,
    /// When the automatic lanes cannot free enough, the model is asked to
    /// call `ctx_keep`: it names what it still needs, and everything else
    /// goes. For sessions with no summarizer, whose own reasoning and replies
    /// otherwise pile up.
    pub ctx_keep: bool,
    /// A person's message gets a hint when memories, earlier history or
    /// commits look relevant to it. Not for sessions another agent started:
    /// their prompts come from that agent, not from a person's question.
    pub auto_memory: bool,
    /// Not used any more. Builds up to 7443f56042 put time markers in a
    /// person's message and declared `prepend` for them. The field stays
    /// because saved session state carries it under `time_marker`, and those
    /// builds require it when they read that state, so dropping it would
    /// leave a rolled-back build unable to read what this one saved.
    #[serde(rename = "time_marker")]
    pub pre_user_prepend: bool,
    /// Older long text is compressed by age when the user turns
    /// `caveman_text_compression` on. Never for a session another agent
    /// started, as in the plugin.
    pub caveman: bool,
}

impl Features {
    /// A session Magic Context does not compact, whose tools it only serves.
    /// As in the plugin with compaction off: no summaries, no reminders, no
    /// clock notes or memory hints.
    pub const NONE: Self = Self {
        summarizer: false,
        keep_first_message: false,
        ctx_keep: false,
        auto_memory: false,
        pre_user_prepend: false,
        caveman: false,
    };
}

/// The features of a preset, or `None` for a preset Magic Context does not
/// know.
pub fn features(preset: &str) -> Option<Features> {
    match preset {
        "head" => Some(Features {
            summarizer: true,
            keep_first_message: false,
            ctx_keep: false,
            auto_memory: true,
            pre_user_prepend: true,
            caveman: true,
        }),
        "worker" | "session" => Some(Features {
            summarizer: false,
            keep_first_message: true,
            ctx_keep: true,
            auto_memory: false,
            pre_user_prepend: true,
            caveman: false,
        }),
        "reader" => Some(Features {
            summarizer: false,
            keep_first_message: true,
            ctx_keep: true,
            auto_memory: false,
            pre_user_prepend: false,
            caveman: false,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    /// Saved features read and write as in the builds before the time
    /// markers went: the `prepend` declaration keeps the member they saved
    /// as `time_marker`, with the same value for each preset.
    #[test]
    fn saved_features_are_unchanged_from_the_previous_build() {
        for (preset, saved) in [
            (
                "head",
                r#"{"summarizer":true,"keep_first_message":false,"ctx_keep":false,"auto_memory":true,"time_marker":true,"caveman":true}"#,
            ),
            (
                "worker",
                r#"{"summarizer":false,"keep_first_message":true,"ctx_keep":true,"auto_memory":false,"time_marker":true,"caveman":false}"#,
            ),
            (
                "reader",
                r#"{"summarizer":false,"keep_first_message":true,"ctx_keep":true,"auto_memory":false,"time_marker":false,"caveman":false}"#,
            ),
        ] {
            let features = super::features(preset).unwrap();
            assert_eq!(serde_json::to_string(&features).unwrap(), saved, "{preset}");
            assert_eq!(
                serde_json::from_str::<super::Features>(saved).unwrap(),
                features,
                "{preset}"
            );
        }
        assert_eq!(super::features("session"), super::features("worker"));
    }

    /// Keep literal preset names in the tables that map them to settings.
    /// Runtime gates use features or the parsed preset, not wire strings.
    /// Transport names the default preset for tools-only routes.
    /// Test-only modules (`…_tests.rs`, `tests.rs` and `tests/`) may also name
    /// presets in the Setup requests they construct; they do not define
    /// production gates.
    /// The dreamer's guidance reader spells `"head"` as core's audience role
    /// for workspace guidance, which is not a preset of this module. The
    /// retire's `session_agent` rows spell `"head"` as a session's role for
    /// its agent, a stored value no code branches on. The app window's status
    /// spells `"head"` for a chat that gets only what stands at its start.
    #[test]
    fn no_gate_outside_the_preset_tables_names_a_preset() {
        const ALLOWED: &[&str] = &[
            "preset.rs",
            "catalog.rs",
            "catalog_definition.rs",
            "transport.rs",
            "transport_manifest.rs",
            "app_window/routes.rs",
            "app_window/status.rs",
            "dreamer/guidance.rs",
            "retire/rows.rs",
        ];
        let crate_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut offenders = Vec::new();
        for root in [
            crate_root.join("src"),
            crate_root.join("../mc-base/src"),
            crate_root.join("../mc-ports/src"),
            crate_root.join("../mc-search/src"),
            crate_root.join("../mc-view/src"),
            crate_root.join("../mc-summary/src"),
            crate_root.join("../mc-dreamer/src"),
            crate_root.join("../mc-module/src"),
        ] {
            let mut folders = vec![root.clone()];
            while let Some(folder) = folders.pop() {
                for entry in std::fs::read_dir(&folder).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        folders.push(path);
                        continue;
                    }
                    let relative = path.strip_prefix(&root).unwrap();
                    let allowed = relative.starts_with("catalog")
                        || ALLOWED
                            .iter()
                            .any(|file| relative == std::path::Path::new(file));
                    let name = relative.to_string_lossy();
                    let test_file = name.ends_with("_tests.rs")
                        || relative
                            .iter()
                            .any(|part| part == "tests" || part == "tests.rs");
                    if !name.ends_with(".rs") || test_file || allowed {
                        continue;
                    }
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (number, line) in text.lines().enumerate() {
                        if ["\"head\"", "\"worker\"", "\"reader\""]
                            .iter()
                            .any(|preset| line.contains(preset))
                        {
                            offenders.push(format!(
                                "{}:{}: {}",
                                relative.display(),
                                number + 1,
                                line.trim()
                            ));
                        }
                    }
                }
            }
        }
        assert!(offenders.is_empty(), "{offenders:#?}");
    }
}
