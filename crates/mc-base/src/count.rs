//! Counts text composed by ck-mc in the vocabulary of the model that will read it.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::calibration::{local_budget, DecisionCalibration};
use cortexkit_tokens::Family;

#[derive(Clone, Copy, Debug)]
pub struct Counter {
    family: Option<Family>,
    calibration: DecisionCalibration,
}

impl Counter {
    pub fn for_model(model_key: Option<&str>) -> Self {
        let choice = cortexkit_tokens::family_for_model(model_key.unwrap_or(""));
        let family = (choice.exact && choice.family.is_built()).then_some(choice.family);
        Self {
            family,
            calibration: if family.is_some() {
                DecisionCalibration::exact()
            } else {
                DecisionCalibration::for_model(model_key)
            },
        }
    }

    pub fn count(self, text: &str) -> u64 {
        let _timing = crate::notice_cost_timing::span("counter.count");
        #[cfg(any(test, feature = "test-support"))]
        BYTES_COUNTED.set(BYTES_COUNTED.get() + text.len() as u64);
        match self.family {
            Some(family) => cortexkit_tokens::count(family, text)
                .expect("the counter only selects built vocabularies"),
            None => mc_tokenizer::estimate_tokens(text) as u64,
        }
    }

    pub fn calibration(self) -> DecisionCalibration {
        self.calibration
    }

    /// Exact counts need no conversion; estimated counts use calibration to
    /// convert the provider budget to local units.
    pub fn local_budget(self, provider_tokens: f64) -> f64 {
        if self.family.is_some() {
            return provider_tokens;
        }
        local_budget(
            provider_tokens,
            self.calibration
                .prose_ratio
                .max(self.calibration.tools_ratio),
        )
    }

    pub fn family(self) -> Option<Family> {
        self.family
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn estimated_for_model(model_key: Option<&str>) -> Self {
        Self {
            family: None,
            calibration: DecisionCalibration::for_model(model_key),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// How many bytes of text [`Counter::count`] was given on this thread.
    pub static BYTES_COUNTED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A piece's token count and a hash of the text it was counted on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counted {
    pub tokens: u64,
    pub text: u64,
}

/// The hash a count is kept with. Counts live only in memory, so the
/// standard library's hasher, fixed within a build, is enough.
pub fn text_hash(text: &str) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::hash::DefaultHasher::new();
    hasher.write(text.as_bytes());
    hasher.finish()
}

/// The counts of texts a history fold prices again every time, by what each
/// text belongs to. A count is kept with a hash of the text it was made on
/// and used again only for that same text, so a changed text is counted
/// afresh, and per token family, since each counts differently.
#[derive(Debug)]
pub struct KeptCounts<K>(Mutex<HashMap<(Option<Family>, K), Counted>>);

impl<K> Default for KeptCounts<K> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K: Eq + Hash> KeptCounts<K> {
    /// The tokens of `text`, the text `key` has now.
    pub fn count(&self, counter: Counter, key: K, text: &str) -> u64 {
        let key = (counter.family, key);
        let hash = text_hash(text);
        let kept = self.lock().get(&key).copied();
        if let Some(kept) = kept.filter(|kept| kept.text == hash) {
            return kept.tokens;
        }
        // Counted without the lock: other sessions price their texts too.
        let tokens = counter.count(text);
        self.lock().insert(key, Counted { tokens, text: hash });
        tokens
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<(Option<Family>, K), Counted>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_count_is_used_only_for_the_same_text_in_the_same_vocabulary() {
        let kept = KeptCounts::default();
        let claude = Counter::for_model(Some("anthropic/claude-opus-5-5"));
        let other = Counter::for_model(Some("test/model"));
        let (first, second) = ("one text to count", "another text, a longer one");
        for (counter, text, counted) in [
            (claude, first, true),
            (claude, first, false),
            (other, first, true),
            (claude, second, true),
            (claude, second, false),
            (other, first, false),
            (claude, first, true),
        ] {
            BYTES_COUNTED.set(0);
            assert_eq!(kept.count(counter, 7, text), counter.count(text));
            let once = text.len() as u64;
            assert_eq!(
                BYTES_COUNTED.get(),
                if counted { 2 * once } else { once },
                "{text}"
            );
        }
    }

    #[test]
    fn unknown_and_approximate_models_keep_the_estimator() {
        // Older Gemini and names without a revision map to Gemini's
        // vocabulary only as an approximation, so they stay estimated.
        for model in [
            "test/model",
            "anthropic/claude-haiku-5-5",
            "google/gemini-2.5-pro",
            "google/gemini-flash-latest",
        ] {
            let counter = Counter::for_model(Some(model));
            assert_eq!(counter.family(), None);
            let text = "Read src/session.rs, preserve the cached prefix, then cargo test.";
            assert_eq!(
                counter.count(text),
                mc_tokenizer::estimate_tokens(text) as u64
            );
            assert_eq!(
                counter.calibration().prose_ratio,
                DecisionCalibration::for_model(Some(model)).prose_ratio
            );
        }
    }

    #[test]
    fn opus_counts_in_its_exact_vocabulary() {
        let counter = Counter::for_model(Some("anthropic/claude-opus-5-5"));
        assert_eq!(counter.family(), Some(Family::ClaudeV5));
        assert!(counter.calibration().seeded);
        assert_eq!(counter.local_budget(1000.0), 1000.0);
        assert_eq!(
            counter.count("hello world"),
            cortexkit_tokens::count(Family::ClaudeV5, "hello world").unwrap()
        );
    }
}
