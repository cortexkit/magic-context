use std::sync::LazyLock;

use serde::Deserialize;

pub const BUNDLED: &str = include_str!("../../../mc-module/src/memory_profile/history.json");

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistorySettings {
    pub target_tokens: u64,
    pub threshold: f64,
    pub title_weight: f64,
    pub share: f64,
    pub asked: [usize; 4],
    pub accepted: [usize; 4],
}

/// History's product defaults. The profile package format is a published
/// contract; these numbers are not part of it, so ck-mc bundles them with
/// its profile loader instead of accepting them from installed profiles.
pub fn history_settings() -> &'static HistorySettings {
    static SETTINGS: LazyLock<HistorySettings> =
        LazyLock::new(|| parse(BUNDLED).expect("invalid bundled history profile defaults"));
    &SETTINGS
}

fn parse(source: &str) -> Result<HistorySettings, String> {
    let settings: HistorySettings = serde_json::from_str(source).map_err(|e| e.to_string())?;
    if !(1..=i64::MAX as u64).contains(&settings.target_tokens) {
        return Err("target_tokens must fit in a positive SQLite integer".into());
    }
    for (name, fraction) in [
        ("threshold", settings.threshold),
        ("title_weight", settings.title_weight),
        ("share", settings.share),
    ] {
        if !(0.0..=1.0).contains(&fraction) {
            return Err(format!("{name} must be between 0 and 1"));
        }
    }
    for (i, (asked, accepted)) in settings
        .asked
        .into_iter()
        .zip(settings.accepted)
        .enumerate()
    {
        if asked == 0 || asked > accepted || accepted > i64::MAX as usize {
            return Err(format!(
                "P{} lengths must satisfy 0 < asked <= accepted <= SQLite integer max",
                i + 1
            ));
        }
    }
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bundled_base_history_has_the_reviewed_numbers() {
        let settings = history_settings();
        assert_eq!(settings.target_tokens, 35_000);
        assert_eq!(settings.threshold, 0.30);
        assert_eq!(settings.title_weight, 0.5);
        assert_eq!(settings.share, 0.10);
        assert_eq!(settings.asked, [2_800, 1_200, 400, 120]);
        assert_eq!(settings.accepted, [3_000, 1_300, 450, 140]);
    }

    #[test]
    fn rejects_unknown_keys_missing_keys_and_out_of_range_numbers() {
        let original: serde_json::Value = serde_json::from_str(BUNDLED).unwrap();
        for (field, value) in [
            ("extra", json!(true)),
            ("target_tokens", json!(0)),
            ("target_tokens", json!(-1)),
            ("target_tokens", json!(i64::MAX as u64 + 1)),
            ("threshold", json!(-0.01)),
            ("threshold", json!(1.01)),
            ("title_weight", json!(-0.01)),
            ("title_weight", json!(1.01)),
            ("share", json!(-0.01)),
            ("share", json!(1.01)),
            ("asked", json!([2_800, 1_200, 400, 0])),
            ("asked", json!([2_800, 1_200, 400, 141])),
            ("accepted", json!([3_000, 1_300, 450, 0])),
            ("accepted", json!([3_000, 1_300, 450, 119])),
            ("accepted", json!([3_000, 1_300, 450, i64::MAX as u64 + 1])),
            ("asked", json!([2_800, 1_200, 400])),
            ("accepted", json!([3_000, 1_300, 450, 140, 10])),
        ] {
            let mut bad = original.clone();
            bad[field] = value;
            assert!(
                parse(&bad.to_string()).is_err(),
                "accepted {field}: {}",
                bad[field]
            );
        }
        let mut missing = original;
        missing.as_object_mut().unwrap().remove("target_tokens");
        assert!(parse(&missing.to_string()).is_err());
        assert!(parse("not JSON").is_err());
    }
}
