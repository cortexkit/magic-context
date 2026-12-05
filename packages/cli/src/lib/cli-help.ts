import { HARNESS_NAMES } from "../adapters/types";

interface CommandHelp {
    description: string;
    writes?: string;
    details?: string;
    options?: Record<string, string>;
    required?: string;
    positionals?: number;
}

const harnessOption = `--harness <${Object.keys(HARNESS_NAMES).join("|")}>`;
const selectHarness = "Target OpenCode (1 or 2), Pi, or Oh My Pi. Omit to detect installed hosts.";

const mergeIdentityHelp: CommandHelp = {
    description:
        "List split project identities, or preview a merge from one identity into another.",
    writes: "An applied merge backs up context.db and the project identity files, then updates them. Close all hosts first.",
    options: {
        "--from <identity-or-folder>":
            "Choose the source identity or the folder it used to identify.",
        "--to <identity>": "Choose the receiving identity. Use with --from.",
        "--apply": "Perform the merge instead of just previewing it.",
        "--force": "Allow a target that cannot be found on this machine.",
        "--verbose": "List every missing source folder and orphaned identity file.",
        "--db <path>": "Use this context.db instead of the shared one.",
        "--host-db <path>": "Read session directories from this OpenCode database.",
        "--backup-root <dir>": "Put the backup under this directory.",
        "--dry-run": "Preview without writing (the default with --from and --to).",
        "--yes": "Same as --apply.",
    },
};

export const COMMAND_HELP: Readonly<Record<string, CommandHelp>> = {
    "": {
        description:
            "Set up and maintain Magic Context. Run with npx @cortexkit/magic-context@latest. Add --help to any command to see its options.",
        details: "With no command (or with help), show this overview.",
        options: { "--version, -v": "Print the CLI version and exit." },
    },
    setup: {
        description: "Set up Magic Context for OpenCode, Pi, or Oh My Pi.",
        writes: "Registers the plugin, updates host and Magic Context settings, creates context.db if needed, and offers to install the Dashboard app.",
        options: {
            [harnessOption]: selectHarness,
            "--dry-run": "Preview setup without writing files.",
            "--dashboard": "Install or update the Dashboard without asking.",
            "--no-dashboard": "Skip the Dashboard offer.",
        },
    },
    doctor: {
        description: "Check installed hosts and fix configuration issues.",
        writes: "Can update host and Magic Context settings, clear plugin caches, and finish interrupted session migrations in context.db and session files.",
        options: {
            [harnessOption]: selectHarness,
            "--fix":
                "Repair supported store or config issues on OpenCode 1 and 2 and Pi, and clear stale plugin caches on OpenCode 2 and Pi. Oh My Pi repairs need --force.",
            "--force":
                "Clear plugin caches even when current on OpenCode 1 and 2; on Pi, repair settings and force cache cleanup; on Oh My Pi, repair host and Magic Context settings.",
            "--clear":
                "Choose which installed hosts’ plugin caches to delete, then confirm (all hosts).",
            "--verbose": "Print long listings in full (OpenCode 1 and 2).",
            "--issue": "Collect diagnostics and open a GitHub issue (all hosts).",
            "--report <path>":
                "Write diagnostic files to this path without prompting, instead of opening an issue (all hosts; implies --issue).",
            "--check-v22-backfill":
                "Show the status of the shared memory database upgrade (all hosts).",
            "--retry-v22-backfill": "Retry failed memory upgrade rows in context.db (all hosts).",
            "--rekey-v22-dir-identity <path>":
                "Update old folder-based project keys in context.db (all hosts).",
        },
    },
    "doctor store": { description: "Manage the shared Magic Context database." },
    "doctor store init": {
        description:
            "Create the shared Magic Context database without a host. Existing databases are reported without changes. Respects XDG_DATA_HOME and MAGIC_CONTEXT_STORAGE_DIR.",
        writes: "Creates context.db and its parent directory if they do not exist.",
    },
    "doctor single-store": {
        description:
            "Move data into the shared database or restore missing session history after the move.",
    },
    "doctor single-store migrate": {
        description:
            "Move Rust mode data from store.db to context.db. Quit all hosts and stop the Magic Context service first (`ck stop magic-context`).",
        writes: "Backs up both databases, merges data into context.db, and removes the moved data from store.db.",
        options: {
            "--ck-mc <path>": "Use this Magic Context engine executable.",
            "--backup-root <dir>":
                "Put the backup under this directory (default: backups under the data directory).",
            "--dry-run": "Check the migration on scratch copies without changing either database.",
            "--skip-foreign": "Leave rows from another context database only in the backup.",
            "--prefer <project>=store|context":
                "Choose which database wins for a disputed project (repeatable).",
            "--prefer-history <session>=store|context":
                "Choose which copy of a session’s history to keep (repeatable).",
            "--accept-id-change": "Allow memory IDs in Claude Code sessions to change.",
        },
    },
    "doctor single-store repair-history": {
        description:
            "Preview recovery of missing session history from a single-store migration backup.",
        writes: "With --apply, backs up the current databases and restores history in context.db.",
        required: "--from-backup <dir>",
        options: {
            "--from-backup <dir>": "Read from this migration backup (required).",
            "--session <id>": "Limit recovery to this session (repeatable).",
            "--ck-mc <path>": "Use this Magic Context engine executable.",
            "--backup-root <dir>": "Put the new backup under this directory.",
            "--apply": "Restore the history instead of only previewing the changes.",
            "--live":
                "Allow repair even if hosts hold the databases; requires --apply and at least one --session.",
        },
    },
    "doctor merge-identities": mergeIdentityHelp,
    "doctor merge-identity": {
        ...mergeIdentityHelp,
        description: `Alias for doctor merge-identities. ${mergeIdentityHelp.description}`,
    },
    "doctor project-ids": { description: "Plan or apply registered project identity cutover." },
    "doctor project-ids plan": {
        description:
            "Plan registered project identity cutover online without changing either store.",
        options: {
            "--db <path>": "Use this context.db instead of the shared one.",
            "--host-db <path>": "Read session directories from this OpenCode database.",
        },
    },
    "doctor project-ids apply": {
        description: "Apply an offline project identity cutover plan.",
        required: "[--check] <plan>",
        positionals: 1,
        options: {
            "--check": "Check cutover preconditions without writing.",
            "--db <path>": "Use this context.db instead of the shared one.",
            "--host-db <path>": "Use this OpenCode database.",
        },
    },
    "doctor history": { description: "Inspect and repair OpenCode 1 session history." },
    "doctor history heal": { description: "Plan or apply a standalone history repair." },
    "doctor history heal plan": {
        description: "Plan standalone OpenCode 1 history repairs without changing the stores.",
        required: "--host-db <path>",
        options: {
            "--host-db <path>": "Read this OpenCode 1 database (required).",
            "--db <path>": "Use this context.db instead of the shared one.",
            "--session <id>": "Limit the plan to this session (repeatable).",
        },
    },
    "doctor history heal apply": {
        description: "Apply a checked OpenCode 1 history repair plan.",
        writes: "Stop the hosts, ck-mc and dashboard first. Backs up both stores before repairing them.",
        details:
            "Reapplying an unchanged completed plan is a no-op. Gap repairs queue partial recomp work for the next historian run.",
        required: "[--check] <plan>",
        positionals: 1,
        options: { "--check": "Re-plan and check without writing." },
    },
    "doctor migrate": {
        description: "Copy an OpenCode 1 session into a new Pi or Oh My Pi session.",
        writes: "Creates a session JSONL file and copies Magic Context summaries and facts into context.db under the new session ID.",
        details:
            "Keeps text, reasoning text, tool calls and results, and token counts. It omits file contents and reasoning signatures. If interrupted, the next migration or plain doctor run resumes or cleans up the incomplete copy.",
        required: "--from opencode --to <pi|omp> --session <id>",
        options: {
            "--from opencode": "Use OpenCode as the source (required).",
            "--to <pi|omp>": "Choose Pi or Oh My Pi as the destination (required).",
            "--session <id>": "Copy this OpenCode session (required).",
            "--max-messages <n>":
                "Copy at most this many of the most recent source messages (a positive whole number).",
            "--dry-run": "Preview the migration without writing files or database rows.",
        },
    },
    "doctor migrate-session": {
        description: "Move an OpenCode 1 session to another working directory or project.",
        writes: "Backs up and updates opencode.db and context.db. Quit OpenCode before moving the session.",
        required: "--session <id> --to <dir>",
        options: {
            "--session <id>": "Move this OpenCode session (required).",
            "--to <dir>": "Use this existing directory as the destination (required).",
            "--memories <action>":
                "Skip the memory prompt: move-all, move-originated, copy-all, copy-originated, or leave.",
            "--dry-run": "Show the move plan without writing anything.",
            "--yes": "Skip the confirmations, including the check that OpenCode is stopped.",
        },
    },
    "doctor repair-db": {
        description:
            "Back up and salvage a corrupted shared database. Salvage requires a sqlite3 shell with recovery support.",
        writes: "Backs up context.db and replaces it with the recovered database or, only after separate confirmation, an empty database.",
    },
    "doctor git-fts-map": {
        description:
            "Check the index used to search Git commits. Read-only unless you request repair.",
        writes: "With --repair, backs up context.db and store.db and repairs the Git commit search map. Stop all hosts first.",
        options: {
            "--repair": "Repair the map instead of just reporting on it.",
            "--backup-root <dir>": "Put the repair backup under this directory.",
        },
    },
    "doctor list-hidden-sessions": {
        description:
            "List the hidden OpenCode 2 sessions Magic Context reuses for summaries and background work. Read-only.",
    },
    "doctor --prune-discovery": {
        description:
            "Remove stale connection records and ask before removing records whose owners cannot be verified. Close all hosts before removing unverified records.",
        writes: "Deletes connection records and empty connection-record directories under the Magic Context data directory.",
        options: { "--yes, -y": "Remove unverified records without asking." },
    },
};

export const HELP_OPTION = "--help, -h";

export function hasHelpFlag(args: readonly string[]): boolean {
    return args.includes("--help") || args.includes("-h");
}

export function childCommands(path: string): string[] {
    const prefix = path ? `${path} ` : "";
    return Object.keys(COMMAND_HELP).filter(
        (key) =>
            key.startsWith(prefix) &&
            key.length > prefix.length &&
            !key.slice(prefix.length).includes(" "),
    );
}

export function renderHelp(path: string): string {
    const command = COMMAND_HELP[path];
    if (!command) throw new Error(`Missing help for command: ${path}`);
    const children = childCommands(path);
    const invocation = path ? `magic-context ${path}` : "magic-context";
    const usage = [invocation, command.required, "[options]"].filter(Boolean).join(" ");
    const lines = [`Usage: ${usage}`];
    if (children.length) lines.push(`       ${invocation} <command> [options]`);
    lines.push("", command.description);
    if (command.writes) lines.push("", command.writes);
    if (command.details) lines.push("", command.details);
    lines.push("", "Options:");
    for (const [option, description] of Object.entries(command.options ?? {})) {
        lines.push(`  ${option}  ${description}`);
    }
    lines.push(`  ${HELP_OPTION}  Show this help and exit.`);
    if (children.length) {
        lines.push("", "Commands:");
        for (const child of children) {
            lines.push(
                `  ${child.slice(path ? path.length + 1 : 0)}  ${COMMAND_HELP[child]?.description}`,
            );
        }
    }
    return lines.join("\n");
}

export function helpHint(path: string): string {
    return `Run \`${["magic-context", path, "--help"].filter(Boolean).join(" ")}\` for usage.`;
}
