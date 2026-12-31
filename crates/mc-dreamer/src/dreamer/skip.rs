//! A skipped task has a diagnostic for the log and a separate, safe sentence
//! for the app. Only the sentence goes in the schedule and run history.

pub const PERSON_PREFIX: &str = "Skipped because";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reason {
    pub kind: Kind,
    pub technical: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    MultipleFolders { count: usize, task: String },
    NoApprovedFolder,
    FolderListUnavailable,
    FolderMissing,
    NoGitHistory,
    NoCodeReader,
    Disabled,
    TaskNotDeclared,
    PackRefused,
    NoProjectPack,
    NoWorkspacePack,
    PackChanged,
    ProjectUnavailable,
    WorkspaceTooSmall,
    LeftWorkspace,
    WorkspaceUnconfirmed,
    RoleElsewhere,
    ProjectRoleElsewhere,
    RoleUnconfirmed,
    ChatDeleted,
    InputDeleted,
    FolderRunStopped,
    DocsProposalPending,
}

impl Reason {
    pub(crate) fn new(kind: Kind, technical: impl Into<String>) -> Self {
        Self {
            kind,
            technical: technical.into(),
        }
    }

    pub(crate) fn person(&self) -> String {
        self.kind.person()
    }
}

impl Kind {
    fn person(&self) -> String {
        let explanation = match self {
            Self::MultipleFolders { count, task } => {
                let numbers = [
                    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
                ];
                let count = numbers
                    .get(*count)
                    .map_or_else(|| count.to_string(), |word| (*word).to_owned());
                let task = super::engine::task_words(task).map_or("This task", |(title, _)| title);
                return format!("{PERSON_PREFIX} this project has {count} folders. {task} works only for projects with one.");
            }
            Self::NoApprovedFolder => "this project has no approved folder.",
            Self::FolderListUnavailable => "the list of project folders could not be read.",
            Self::FolderMissing => "the project's folder isn't on this computer.",
            Self::NoGitHistory => "the project's folder has no version history.",
            Self::NoCodeReader => "this computer could not read the project's code.",
            Self::Disabled => "this task is off for this project.",
            Self::TaskNotDeclared => "the project's memory pack no longer includes this task.",
            Self::PackRefused => "the project's memory pack could not be used.",
            Self::NoProjectPack => {
                "none of the projects on this computer has a usable memory pack."
            }
            Self::NoWorkspacePack => "none of this workspace's projects has a usable memory pack.",
            Self::PackChanged => "the project's memory pack changed.",
            Self::ProjectUnavailable => "the project this task uses is no longer available.",
            Self::WorkspaceTooSmall => "this workspace has fewer than two projects.",
            Self::LeftWorkspace => "this project is no longer in the workspace.",
            Self::WorkspaceUnconfirmed => {
                "this computer could not check whether the project is still in the workspace."
            }
            Self::RoleElsewhere => "another computer does this nightly work.",
            Self::ProjectRoleElsewhere => "another computer does this project's nightly work.",
            Self::RoleUnconfirmed => {
                "this computer could not confirm that it should do this nightly work."
            }
            Self::ChatDeleted => "a conversation this task used was deleted.",
            Self::InputDeleted => "some of the data this task was working from was deleted.",
            Self::FolderRunStopped => "this task stopped before it could work on this folder.",
            Self::DocsProposalPending => {
                "a suggested documentation update for another folder is still pending."
            }
        };
        format!("{PERSON_PREFIX} {explanation}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_skip_kind_has_short_person_facing_copy() {
        use Kind::*;
        for kind in [
            MultipleFolders {
                count: 2,
                task: "keeper".into(),
            },
            MultipleFolders {
                count: 9,
                task: "maintain-docs".into(),
            },
            MultipleFolders {
                count: 10,
                task: "verify".into(),
            },
            MultipleFolders {
                count: 2,
                task: "internal-task-id".into(),
            },
            NoApprovedFolder,
            FolderListUnavailable,
            FolderMissing,
            NoGitHistory,
            NoCodeReader,
            Disabled,
            TaskNotDeclared,
            PackRefused,
            NoProjectPack,
            NoWorkspacePack,
            PackChanged,
            ProjectUnavailable,
            WorkspaceTooSmall,
            LeftWorkspace,
            WorkspaceUnconfirmed,
            RoleElsewhere,
            ProjectRoleElsewhere,
            RoleUnconfirmed,
            ChatDeleted,
            InputDeleted,
            FolderRunStopped,
            DocsProposalPending,
        ] {
            let sentence =
                Reason::new(kind.clone(), "technical diagnostic for /private/example").person();
            assert!(
                sentence.starts_with("Skipped because "),
                "{kind:?}: {sentence}"
            );
            assert!(
                sentence.ends_with('.') && sentence.chars().count() <= 160,
                "{kind:?}: {sentence}"
            );
            let without_title = match &kind {
                MultipleFolders { task, .. } => super::super::engine::task_words(task).map_or_else(
                    || sentence.clone(),
                    |(title, _)| sentence.replace(title, ""),
                ),
                _ => sentence.clone(),
            }
            .to_lowercase();
            for banned in [
                "keeper",
                "dreamer",
                "historian",
                "entorhinal",
                "root",
                "lease",
                "lock",
                "internal-task-id",
                "/private/example",
            ] {
                assert!(!without_title.contains(banned), "{kind:?}: {sentence}");
            }
        }
    }
}
