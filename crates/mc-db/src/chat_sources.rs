use std::collections::BTreeSet;
use std::sync::Arc;

/// A session id can name different chats in different harnesses.
pub type Keys = BTreeSet<(String, String)>;
pub type ReadSources = Arc<dyn Fn() -> Sources + Send + Sync>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Sources {
    #[default]
    Unrestricted,
    Mixed {
        personal: Arc<Keys>,
        known: Arc<Keys>,
    },
    Unreadable,
}

pub const UNVERIFIED: &str = "The chats this task can read could not be verified.";

impl Sources {
    pub fn from_chats(chats: Option<Keys>, has_local_project: bool) -> Self {
        match chats {
            None => Self::Unreadable,
            Some(keys) if keys.is_empty() && !has_local_project => Self::Unrestricted,
            Some(personal) => Self::Mixed {
                personal: Arc::new(personal),
                known: Arc::default(),
            },
        }
    }

    pub fn with_known(mut self, keys: Keys) -> Self {
        if let Self::Mixed { known, .. } = &mut self {
            *known = Arc::new(keys);
        }
        self
    }

    pub fn restricted(&self) -> bool {
        matches!(self, Self::Mixed { .. })
    }

    pub fn personal(&self) -> Option<&Keys> {
        match self {
            Self::Mixed { personal, .. } => Some(personal),
            _ => None,
        }
    }

    pub fn known(&self) -> Option<&Keys> {
        match self {
            Self::Mixed { known, .. } => Some(known),
            _ => None,
        }
    }

    pub fn excludes(&self, harness: &str, session: &str) -> String {
        self.personal()
            .filter(|keys| !keys.is_empty())
            .map_or_else(String::new, |keys| {
                format!(
                    " AND NOT {}",
                    matches_keys(&sql_keys(keys), harness, session)
                )
            })
    }
}

pub fn sql_keys(keys: &Keys) -> String {
    serde_json::to_string(keys)
        .expect("chat keys serialize")
        .replace('\'', "''")
}

/// `harness` and `session` are fixed SQL expressions supplied by the caller.
pub fn matches_keys(encoded: &str, harness: &str, session: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM json_each('{encoded}') AS personal\n\
                WHERE json_extract(personal.value, '$[0]') = {harness}\n\
                  AND json_extract(personal.value, '$[1]') = {session})"
    )
}

/// A chat's setup request marks its kind before it enqueues any transcript
/// writes. Moving a chat from another app saves the destination's mark before
/// copying evidence. A visible evidence row therefore has a mark the later
/// scan can see.
/// Keep any exclusions and known identities seen at either end of a read.
pub fn verified<T>(
    current: &ReadSources,
    mut read: impl FnMut(&Sources) -> Result<T, String>,
) -> Result<T, String> {
    let mut before = current();
    for _ in 0..3 {
        if before == Sources::Unreadable {
            break;
        }
        let value = read(&before)?;
        let after = match (current(), &before) {
            (Sources::Unreadable, _) => break,
            (Sources::Unrestricted, _) => return Ok(value),
            (
                Sources::Mixed { personal, known },
                Sources::Mixed {
                    personal: prior,
                    known: prior_known,
                },
            ) => {
                if personal.is_subset(prior) && known.is_subset(prior_known) {
                    return Ok(value);
                }
                Sources::Mixed {
                    personal: Arc::new(prior.union(&personal).cloned().collect()),
                    known: Arc::new(prior_known.union(&known).cloned().collect()),
                }
            }
            (after, _) => after,
        };
        before = after;
    }
    Err(UNVERIFIED.into())
}
