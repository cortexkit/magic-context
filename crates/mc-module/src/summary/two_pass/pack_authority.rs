//! The memory pack a fact was written under, and the authority a live chat can
//! use to admit it. No archive bytes or authority are stored with the send.

use std::sync::{Arc, LazyLock, RwLock, RwLockReadGuard};

use serde_json::Value;

use crate::memory_levels::Authority;
use crate::memory_profile::{visibility::Reader, MemoryContext};

pub(super) const PACK_DIGEST: &str = "memoryPackDigest";
pub(super) const PACK_NAME: &str = "memoryPack";
pub(super) const READER_DIGEST: &str = "memoryReaderDigest";
pub(super) const REFUSED: &str = "memory_pack_refused";
pub(super) const CHANGED: &str = "memory_pack_changed";

static CODING: LazyLock<(String, String)> = LazyLock::new(|| {
    let profile = crate::memory_profile::bundled_swe().expect("compiled coding pack");
    (profile.name, profile.digest)
});

#[derive(Clone, Default)]
pub(crate) struct Live(Arc<RwLock<Current>>);

impl Live {
    pub(crate) fn update(&self, context: &MemoryContext, authority: Option<&Authority>) {
        let next = Current::of_context(context, authority);
        let mut current = self.0.write().expect("live memory authority");
        *current = Current {
            revision: current.revision + 1,
            ..next
        };
    }

    pub(super) fn read(&self) -> RwLockReadGuard<'_, Current> {
        self.0.read().expect("live memory authority")
    }

    pub(crate) fn matches_record(&self, name: Option<&str>, digest: Option<&str>) -> bool {
        self.read().matches(&Expected {
            name: name.map(str::to_owned),
            digest: digest.map(str::to_owned),
        })
    }
}

impl Current {
    pub(super) fn of_context(context: &MemoryContext, authority: Option<&Authority>) -> Self {
        let profile = crate::memory_profile::prompt_profile(Some(context)).ok();
        let reader = Reader::checked_for_session(Some(context));
        let reader_digest = reader.as_ref().and(context.profile.digest.clone());
        let digest = profile.as_ref().map(|profile| profile.digest.clone());
        let compiled = profile
            .filter(|profile| profile.digest == CODING.1)
            .map(|profile| profile.name);
        Self {
            revision: 0,
            digest,
            compiled,
            refused: crate::memory_categories::refusal(context).is_some(),
            authority: authority.cloned(),
            reader: reader.unwrap_or_default(),
            reader_digest,
        }
    }
}

pub(super) struct Current {
    pub revision: u64,
    pub digest: Option<String>,
    pub compiled: Option<String>,
    pub authority: Option<Authority>,
    pub reader: Reader,
    pub reader_digest: Option<String>,
    refused: bool,
}

impl Default for Current {
    fn default() -> Self {
        Self {
            revision: 0,
            digest: Some(CODING.1.clone()),
            compiled: Some(CODING.0.clone()),
            authority: None,
            reader: Reader::default(),
            reader_digest: None,
            refused: false,
        }
    }
}

impl Current {
    pub fn refusal(&self, expected: &Expected) -> Option<&'static str> {
        if self.refused {
            return Some(REFUSED);
        }
        (!self.matches(expected)).then_some(CHANGED)
    }

    /// Whether this chat knows its memory pack well enough to say that the
    /// pack a send was made under has changed. After a module start a chat's
    /// pack is read anew; until then it shows no reader, and a send that
    /// recorded one (`reader`) would look changed.
    pub fn can_judge(&self, reader: Option<&str>) -> bool {
        !self.refused && (reader.is_none() || self.reader_digest.is_some())
    }

    fn matches(&self, expected: &Expected) -> bool {
        match &expected.digest {
            Some(digest) => self.digest.as_ref() == Some(digest),
            None => self.compiled.as_deref() == Some(expected.name.as_deref().unwrap_or(&CODING.0)),
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Expected {
    pub name: Option<String>,
    pub digest: Option<String>,
}

impl Expected {
    pub fn from_request(request: &Value) -> Self {
        Self {
            name: request[PACK_NAME].as_str().map(str::to_owned),
            digest: request
                .get(PACK_DIGEST)
                .map(|value| value.as_str().unwrap_or_default().to_owned()),
        }
    }

    pub fn from_prompts(prompts: &crate::summary::prompts::SummaryPrompts) -> Self {
        Self {
            name: prompts.categories.pack().map(str::to_owned),
            digest: Some(prompts.digest.clone()),
        }
    }
}
