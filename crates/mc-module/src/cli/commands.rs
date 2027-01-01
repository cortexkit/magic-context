use std::fmt::Write as _;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Level,
    Delegate,
    Serve,
    Probe,
}

pub struct Spec {
    pub name: &'static str,
    pub parent: Option<Command>,
    pub kind: Kind,
    pub synopsis: &'static str,
    pub description: &'static str,
    pub writes: &'static str,
    pub options: &'static [(&'static str, &'static str)],
    pub notes: &'static str,
    pub usage_exit: u8,
    pub always_json: bool,
}

impl Spec {
    pub fn supports_json(&self) -> bool {
        self.always_json || self.options.iter().any(|(name, _)| *name == "--json")
    }

    const fn level(name: &'static str, parent: Command, description: &'static str) -> Self {
        Self {
            name,
            parent: Some(parent),
            synopsis: "",
            description,
            ..ROOT
        }
    }

    const fn probe(name: &'static str, description: &'static str) -> Self {
        Self {
            kind: Kind::Probe,
            ..Self::level(name, Command::Root, description)
        }
    }
}

const ROOT: Spec = Spec {
    name: "",
    parent: None,
    kind: Kind::Level,
    synopsis: "[command] [options]",
    description: "Manage Magic Context for runner-hosted sessions.",
    writes: "",
    options: &[],
    notes: "",
    usage_exit: 2,
    always_json: false,
};

// scripts/place-ck-mc.sh reads this declaration from the deployed binary's
// source revision before comparing its template list with the staged binary's.
const PRINT_TEMPLATES: &str = "--print-templates";

// Every variant handled by the binary's exhaustive dispatch has a help entry.
macro_rules! commands {
    ($($id:ident => $spec:expr),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Command { $($id),+ }

        pub const COMMANDS: &[(Command, Spec)] = &[$((Command::$id, $spec)),+];
    };
}

commands! {
    Root => ROOT,
    Lab => Spec {
        synopsis: "<command>",
        usage_exit: 1,
        ..Spec::level("lab", Command::Root, "Run Magic Context experiments.")
    },
    LabRun => Spec {
        synopsis: "<absolute-spec-path>",
        writes: "The running module writes experiment artifacts to the output directory from the spec.",
        usage_exit: 1,
        ..Spec::level("run", Command::Lab, "Run a dreamer experiment in the running module and print the output directory.")
    },
    LabSummary => Spec {
        synopsis: "<absolute-spec-path>",
        writes: "The running module writes experiment artifacts to the output directory from the spec.",
        usage_exit: 1,
        ..Spec::level("summary", Command::Lab, "Run a summary experiment in the running module and print the output directory.")
    },
    LabHistory => Spec {
        synopsis: "--store DIR --session ID --harness H --model PROVIDER/MODEL --budget N [--budget N ...] --out DIR [--texts FILE] [--export-inputs] [--runner R]",
        writes: "Creates the output directory and writes replay artifacts there, not to the source store.",
        options: &[
            ("--store DIR", "Read a quiescent copy of mc.db and, if present, sessions.db, with their SQLite sidecars."),
            ("--session ID", "Select the saved session."),
            ("--harness H", "Select the session's harness."),
            ("--model PROVIDER/MODEL", "Use this provider and model to count tokens in the replay."),
            ("--budget N", "Use this positive token budget; repeat to compare budgets."),
            ("--out DIR", "Write replay files to this new directory; it must not exist."),
            ("--texts FILE", "Apply replacement summary texts from this file to the replay copy."),
            ("--export-inputs", "Export the inputs used to render the history."),
            ("--runner R", "Select the runner when looking up saved session state."),
        ],
        usage_exit: 1,
        ..Spec::level("history", Command::Lab, "Replay saved history offline on Unix (macOS or Linux).")
    },
    MoveIn => Spec {
        synopsis: "[--json]",
        writes: "Writes session history and tags to mc.db and installs the session head in sessions.db; stop ck-mc and the session's host first.",
        notes: "See the operator table in docs/architecture/rust-module.md#what-the-operator-does-on-each-outcome.",
        always_json: true,
        ..Spec::level("move-in", Command::Root, "Move a session to a runner. Reads its request as JSON from standard input.")
    },
    Rollback => Spec {
        synopsis: "--db PATH [--check]",
        writes: "Downgrades mc.db from schema 113 to 112, dropping stretch texts that a 113 build will write again. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
        ],
        notes: "An older build can still replay a history block containing super summaries until that session's next full rebuild; the apps cannot name those texts until then.",
        usage_exit: 1,
        ..Spec::level("rollback-context-113", Command::Root, "Prepare a context store for an older build.")
    },
    Rollback114 => Spec {
        synopsis: "--db PATH [--check] [--give-up-deleted-record]",
        writes: "Downgrades mc.db from schema 114 to 113, dropping the record of which agent each session belongs to; a 114 build records it again. It also clears the retire mark of the memory contexts stored in sessions.db beside it. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
            ("--give-up-deleted-record", "Downgrade even when chats of retired agents were deleted here. The record of which chats were deleted goes, so a deleted chat id could then be started again here."),
        ],
        notes: "Run it before rollback-context-113 when going back further. It refuses while a retired agent's chat is being deleted: start this build first so it finishes.",
        usage_exit: 1,
        ..Spec::level("rollback-context-114", Command::Root, "Prepare a context store for a build from before chat deletion on retire.")
    },
    Rollback115 => Spec {
        synopsis: "--db PATH [--check] [--give-up-imports]",
        writes: "Downgrades mc.db from schema 115 to 114, dropping only import bookkeeping. Imported chats, memories and summaries stay. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
            ("--give-up-imports", "Accept losing the receipts that make import reruns idempotent and replay their replies."),
        ],
        notes: "Run it before rollback-context-114 when going back further. A record not marked done blocks rollback even with --give-up-imports; finish or clear the import through its own retry first.",
        usage_exit: 1,
        ..Spec::level("rollback-context-115", Command::Root, "Prepare a context store for a build from before legacy import.")
    },
    Rollback116 => Spec {
        synopsis: "--db PATH [--check] [--give-up-keeper]",
        writes: "Downgrades mc.db from schema 116 to 115, dropping only local keeper records. Memories and their history stay. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
            ("--give-up-keeper", "Accept losing keeper state, including pending verdicts, proposals and lists."),
        ],
        notes: "Run it before rollback-context-115 when going back further. It does not undo changes the keeper already made to memories.",
        usage_exit: 1,
        ..Spec::level("rollback-context-116", Command::Root, "Prepare a context store for a build from before the memory keeper.")
    },
    Rollback117 => Spec {
        synopsis: "--db PATH [--check]",
        writes: "Downgrades mc.db from schema 117 to 116, restoring the old word indexes. Original memories and history stay. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
        ],
        notes: "Run it before rollback-context-116 when going back further.",
        usage_exit: 1,
        ..Spec::level("rollback-context-117", Command::Root, "Prepare a context store for a build from before CJK word search.")
    },
    Rollback118 => Spec {
        synopsis: "--db PATH [--check]",
        writes: "Downgrades mc.db from schema 118 to 117, disabling capture of agent memories and dropping their queued sends, including deletions. Local memories stay. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
        ],
        notes: "Run it before rollback-context-117 when going back further.",
        usage_exit: 1,
        ..Spec::level("rollback-context-118", Command::Root, "Prepare a context store for a build from before agent memories were shared.")
    },
    Rollback119 => Spec {
        synopsis: "--db PATH [--check]",
        writes: "Downgrades mc.db from schema 119 to 118, discarding local project removal reviews. Project data stays. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
        ],
        notes: "Run it before rollback-context-118 when going back further.",
        usage_exit: 1,
        ..Spec::level("rollback-context-119", Command::Root, "Prepare a context store for a build from before project removal reviews.")
    },
    Rollback120 => Spec {
        synopsis: "--db PATH [--check]",
        writes: "Downgrades mc.db from schema 120 to 119. Completed deletions cannot be undone. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
        ],
        notes: "Finish or let in-flight removals complete before rolling back. Run it before rollback-context-119 when going back further. A copy kept on a computer the removal didn't cover can come back after rolling back and upgrading again; nothing is deleted by it.",
        usage_exit: 1,
        ..Spec::level("rollback-context-120", Command::Root, "Prepare a context store for a build that does not act on project removals.")
    },
    Rollback121 => Spec {
        synopsis: "--db PATH [--check]",
        writes: "Downgrades mc.db from schema 121 to 120. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
        ],
        notes: "Refused while a chat that switched harness keeps its message index under an earlier name. Run it before rollback-context-120 when going back further.",
        usage_exit: 1,
        ..Spec::level("rollback-context-121", Command::Root, "Prepare a context store for a build that stores every chat's message index under the chat's current name.")
    },
    Rollback122 => Spec {
        synopsis: "--db PATH [--check]",
        writes: "Downgrades mc.db from schema 122 to 121, dropping what memory and note numbers meant to moved chats before they moved. Memories and notes stay. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
        ],
        notes: "After it, a chat that came from another computer can change the wrong memory by a number it was shown there. Run it before rollback-context-121 when going back further.",
        usage_exit: 1,
        ..Spec::level("rollback-context-122", Command::Root, "Prepare a context store for a build that does not know a moved chat's old memory and note numbers.")
    },
    Rollback123 => Spec {
        synopsis: "--db PATH [--check]",
        writes: "Downgrades mc.db from schema 123 to 122. The summary word index and the added summary vectors are discarded; the summaries remain. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
        ],
        notes: "Run it before rollback-context-122 when going back further.",
        usage_exit: 1,
        ..Spec::level("rollback-context-123", Command::Root, "Prepare a context store for a build without summary word search.")
    },
    Rollback124 => Spec {
        synopsis: "--db PATH [--check]",
        writes: "Downgrades mc.db from schema 124 to 123. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
        ],
        notes: "Removes two indexes and the compatibility mark, but no chat data. Run it before rollback-context-123 when going back further.",
        usage_exit: 1,
        ..Spec::level("rollback-context-124", Command::Root, "Prepare a context store for a build without the indexes on the summarizer's attempts.")
    },
    Rollback125 => Spec {
        synopsis: "--db PATH [--check]",
        writes: "Downgrades mc.db from schema 125 to 124. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
        ],
        notes: "Finish or give up any offline move first. Imported data stays; the move's report goes. Run it before rollback-context-124 when going back further.",
        usage_exit: 1,
        ..Spec::level("rollback-context-125", Command::Root, "Prepare a context store for a build without the offline move.")
    },
    Rollback128 => Spec {
        synopsis: "--db PATH [--check]",
        writes: "Downgrades mc.db from schema 128 to 127. Stop every program using the store first.",
        options: &[
            ("--db PATH", "Select the mc.db to downgrade."),
            ("--check", "Verify the preconditions without changing the store's content; SQLite may create its -wal and -shm files next to it."),
        ],
        notes: "Finish any chat switch with saved summary writes first. Summary words are filed under their present chat again.",
        usage_exit: 1,
        ..Spec::level("rollback-context-128", Command::Root, "Prepare a context store for a build that only searches under a chat's present name.")
    },
    TagFloor => Spec {
        synopsis: "--harness <harness> --session <session id> [--json]",
        options: &[
            ("--harness <harness>", "Select the session's harness."),
            ("--session <session id>", "Select the saved session."),
        ],
        always_json: true,
        ..Spec::level("tag-floor", Command::Root, "Read a session's largest tag number and its tag count from mc.db.")
    },
    Rekey => Spec {
        synopsis: "--from <module> --to <module> --harness <h> --session <id> [--session <id> ...] [--dry-run] [--ignore-pid <pid> ...] [--json]",
        writes: "Changes the runner for existing sessions in sessions.db without migrating either database. ck-mc must be stopped, with automatic restarts disabled.",
        options: &[
            ("--from <module>", "Name the old runner module."),
            ("--to <module>", "Name the new runner module."),
            ("--harness <h>", "Select the sessions' harness."),
            ("--session <id>", "Select a session to rekey; repeat for more sessions."),
            ("--dry-run", "Report the same row counts without writes."),
            ("--ignore-pid <pid>", "On Linux, waive the check for an unreadable unrelated process; repeat for more processes. Never ignore a possible store holder."),
        ],
        notes: "Linux checks /proc for open files; macOS requires lsof. MAGIC_CONTEXT_SESSIONS_STORE overrides sessions.db. The read-only mc.db check (MAGIC_CONTEXT_DB) refuses in-flight historian work and moves; agent-data/journal.json can also hold a move. Check an unreadable process's pid, comm and cmdline before ignoring it on each invocation: pids can be reused. A readable store holder always causes refusal.",
        usage_exit: 1,
        always_json: true,
        ..Spec::level("rekey-runner", Command::Root, "Change the runner name for selected saved sessions offline.")
    },
    Doctor => Spec {
        kind: Kind::Delegate,
        synopsis: "<manifest|check|fix>",
        writes: "The fix form can write repairs to Magic Context stores and files.",
        ..Spec::level("doctor", Command::Root, "Show diagnostic metadata, check an installation, or repair reported problems.")
    },
    DoctorManifest => Spec {
        kind: Kind::Delegate,
        ..Spec::level("manifest", Command::Doctor, "Print the doctor manifest.")
    },
    DoctorCheck => Spec {
        kind: Kind::Delegate,
        synopsis: "[--full] --json",
        options: &[("--full", "Run the full check."), ("--json", "Write findings as JSON.")],
        ..Spec::level("check", Command::Doctor, "Check Magic Context for findings.")
    },
    DoctorFix => Spec {
        kind: Kind::Delegate,
        synopsis: "<id> --digest <sha256:…> [--full]",
        writes: "Applies the selected repair to Magic Context files or stores.",
        options: &[("--digest <sha256:…>", "Select the fix plan by digest."), ("--full", "Recheck in full mode before fixing.")],
        ..Spec::level("fix", Command::Doctor, "Apply a fix for a finding.")
    },
    Packs => Spec {
        synopsis: "<command>",
        ..Spec::level("packs", Command::Root, "Show the built-in memory packs.")
    },
    PacksList => Spec {
        synopsis: "[--json]",
        options: &[("--json", "Write the inventory as JSON.")],
        notes: "The inventory includes ck.json in the file and byte counts. No store or daemon is needed.",
        ..Spec::level("list", Command::Packs, "List the memory packs compiled into this binary.")
    },
    Restore => Spec {
        synopsis: "--here [--run <id>] --json",
        options: &[("--here", "Count what is here without changing the stores."), ("--run <id>", "The restore run, if supplied by CortexKit."), JSON_OPTION],
        ..Spec::level("restore", Command::Root, "Show what is here before restoring a backup.")
    },
    CleanLocalModel => Spec {
        synopsis: "[--yes] [--json]",
        writes: "With --yes, deletes the models folder beside Legacy Magic Context's context.db. It changes no store.",
        options: &[("--yes", "Remove the model. Without it, only say what would go."), ("--json", "Print the result as JSON, with the old database's path and size.")],
        notes: "CortexKit doesn't use this model. If you go back to Legacy Magic Context, it downloads the model again.",
        ..Spec::level("clean-local-model", Command::Root, "Remove the search model that Legacy Magic Context downloaded.")
    },
    Serve => Spec {
        kind: Kind::Serve,
        synopsis: "<connection-file>",
        writes: "Writes to mc.db, sessions.db and the module's data and log directories.",
        ..Spec::level("--subc", Command::Root, "Serve Magic Context; started by the daemon, not by a person.")
    },
    // Scan probes in this order even when their order on argv differs.
    PrintTemplates => Spec::probe(PRINT_TEMPLATES, "Print reminder template IDs and digests."),
    Version => Spec::probe("--version", "Print the binary version and build commit."),
    PrintFences => Spec::probe("--print-fences", "Print the supported mc.db and sessions.db schema versions."),
    PrintStoreNeeds => Spec::probe("--print-store-needs", "Print the highest migration each store needs a program to know."),
    PrintToolPins => Spec::probe("--print-tool-pins", "Print supported tool schema pins."),
    Causes => Spec::probe("--causes", "Print the published list of causes for apps."),
    Manifest => Spec::probe("--manifest", "Print the daemon registration manifest as JSON, without the launch-bound nonce source."),
}

pub const HELP_OPTION: (&str, &str) = ("-h, --help", "Show this help and exit.");
pub const JSON_OPTION: (&str, &str) = (
    "--json",
    "The output is always JSON; this flag does not change it.",
);

impl Command {
    pub fn spec(self) -> &'static Spec {
        &COMMANDS
            .iter()
            .find(|(id, _)| *id == self)
            .expect("command has a help entry")
            .1
    }

    pub fn children(self) -> impl Iterator<Item = (Self, &'static Spec)> {
        COMMANDS
            .iter()
            .filter_map(move |(id, spec)| (spec.parent == Some(self)).then_some((*id, spec)))
    }

    pub fn path(self) -> String {
        let spec = self.spec();
        match spec.parent {
            None => "ck-mc".into(),
            Some(parent) => format!("{} {}", parent.path(), spec.name),
        }
    }

    pub fn usage(self) -> String {
        let spec = self.spec();
        let mut text = format!("Usage: {}", self.path());
        if !spec.synopsis.is_empty() {
            write!(text, " {}", spec.synopsis).unwrap();
        }
        writeln!(text, "\n\n{}", spec.description).unwrap();
        if !spec.writes.is_empty() {
            writeln!(text, "{}", spec.writes).unwrap();
        }
        if !spec.notes.is_empty() {
            writeln!(text, "{}", spec.notes).unwrap();
        }
        let mut commands = self
            .children()
            .filter(|(_, s)| matches!(s.kind, Kind::Level | Kind::Delegate))
            .peekable();
        if commands.peek().is_some() {
            writeln!(text, "\nCommands:").unwrap();
            for (_, child) in commands {
                write!(text, "  {}  {}", child.name, child.description).unwrap();
                if !child.writes.is_empty() {
                    write!(text, " {}", child.writes).unwrap();
                }
                text.push('\n');
            }
        }
        writeln!(text, "\nOptions:").unwrap();
        for &(name, meaning) in std::iter::once(&HELP_OPTION)
            .chain(spec.options)
            .chain(spec.always_json.then_some(&JSON_OPTION))
        {
            writeln!(text, "  {name}  {meaning}").unwrap();
        }
        for (_, child) in self
            .children()
            .filter(|(_, child)| matches!(child.kind, Kind::Probe | Kind::Serve))
        {
            write!(text, "  {}", child.name).unwrap();
            if !child.synopsis.is_empty() {
                write!(text, " {}", child.synopsis).unwrap();
            }
            write!(text, "  {}", child.description).unwrap();
            if !child.writes.is_empty() {
                write!(text, " {}", child.writes).unwrap();
            }
            text.push('\n');
        }
        text
    }
}
