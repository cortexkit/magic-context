//! Who compacts the chat, independently of whether ck-mc supplies memories,
//! project documents and the user profile at the start of the request.

use crate::pass::Settings;
use cortexkit_role_compaction::setup::SetupAnswer;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Management {
    #[default]
    Managed,
    HeadOnly,
    Nothing,
}

/// A single policy for Setup, the tool catalogue, and its system text. The
/// settings used by managed chats do not opt a chat out of compaction.
pub fn manages(_settings: &Settings, _project_id: Option<&str>) -> Management {
    Management::Managed
}

pub(crate) fn personal(config: &crate::config::Config, root: Option<&str>) -> Management {
    match config.personal_mode(root) {
        (false, _) => Management::Nothing,
        (true, false) => Management::HeadOnly,
        (true, true) => Management::Managed,
    }
}

impl Management {
    pub(crate) fn managed(&self) -> bool {
        *self == Self::Managed
    }

    /// `host_compacts` may only answer a runner that offered it. A chat that
    /// is switched off gets `ready` from any other runner, and no new view.
    pub(crate) fn answer(self, host_can_compact: Option<bool>) -> SetupAnswer {
        if self.managed() || host_can_compact != Some(true) {
            SetupAnswer::Ready
        } else {
            SetupAnswer::HostCompacts {
                head: self == Self::HeadOnly,
            }
        }
    }

    /// Leaving compaction to the host needs a host that can compact.
    /// Switching Magic Context off needs nothing from the host.
    pub(crate) fn negotiate(self, host_can_compact: Option<bool>) -> Self {
        if self == Self::HeadOnly && host_can_compact != Some(true) {
            Self::Managed
        } else {
            self
        }
    }
}
