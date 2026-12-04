import { createRequire } from "node:module";
import { loadPluginConfig } from "@magic-context/core/config";
import { setStoragePrivatePermissionEnforcement } from "@magic-context/core/shared/storage-permissions";
import { childCommands, hasHelpFlag, renderHelp } from "./lib/cli-help";
import { isPromptCancelledError } from "./lib/prompts";
import { runSqlitePreflight } from "./lib/sqlite-preflight";

function getVersion(): string {
    const req = createRequire(import.meta.url);
    // In source layout (src/index.ts) package.json is two levels up.
    // In published layout (dist/index.js) it's one level up. Try both so
    // `--version` works regardless of how the binary was launched.
    for (const relPath of ["../../package.json", "../package.json"]) {
        try {
            const pkg = req(relPath) as { version?: unknown };
            if (typeof pkg.version === "string" && pkg.version.length > 0) {
                return pkg.version;
            }
        } catch {
            // try next layout
        }
    }
    return "0.0.0";
}

function valueAfter(args: string[], flag: string): string | null {
    const index = args.indexOf(flag);
    if (index === -1) return null;
    // Reject a flag-shaped value so `--rekey-v22-dir-identity --force` doesn't
    // consume `--force` as the project path (see doctor-pi.ts valueAfter).
    const next = args[index + 1];
    if (next === undefined || next.startsWith("--")) return null;
    return next;
}

export async function main(argv: string[] = process.argv.slice(2)): Promise<number> {
    const [command, ...rest] = argv;
    if (command === undefined || hasHelpFlag([command]) || command === "help") {
        console.log(renderHelp(""));
        return 0;
    }

    if (command === "--version" || command === "-v") {
        console.log(getVersion());
        return 0;
    }

    const [namedPath, depth] = matchCommand(argv);
    // The prune flag can appear anywhere, but never overrides a named subcommand.
    const path =
        namedPath === "doctor" && rest.includes("--prune-discovery")
            ? "doctor --prune-discovery"
            : namedPath;
    // Help must not load configuration, probe SQLite, or import a runner.
    if (path && hasHelpFlag(rest)) {
        const next = argv[depth];
        if (next && !next.startsWith("-") && childCommands(namedPath).length > 0) {
            console.error(`Unknown subcommand: ${namedPath} ${next}`);
            console.log(renderHelp(namedPath));
            return 1;
        }
        console.log(renderHelp(path));
        return 0;
    }

    try {
        setStoragePrivatePermissionEnforcement(
            loadPluginConfig(process.cwd()).storage.enforce_private_permissions,
        );
        // Await here, inside the try: returning the command's promise directly
        // would let a cancelled prompt reject past this handler, so the
        // process-level handler printed "Cancelled." again and exited 1.
        const run = DISPATCH[path];
        if (run) {
            if (command === "doctor" && !(await runSqlitePreflight())) return 1;
            return await run(rest);
        }
    } catch (error) {
        if (isPromptCancelledError(error)) return 0;
        throw error;
    }

    console.error(`Unknown command: ${command}`);
    console.log(renderHelp(""));
    return 1;
}

function matchCommand(argv: readonly string[]): [string, number] {
    let path = "";
    let depth = 0;
    for (const word of argv) {
        const candidate = path ? `${path} ${word}` : word;
        if (word.includes(" ") || !Object.hasOwn(DISPATCH, candidate)) break;
        path = candidate;
        depth++;
    }
    return [path, depth];
}

const runStore = async (rest: string[]) => {
    const { runDoctorStoreCli } = await import("./commands/doctor-store");
    return runDoctorStoreCli(rest.slice(1));
};
const runSingleStore = async (rest: string[]) => {
    const { runDoctorSingleStoreCli } = await import("./commands/doctor-single-store");
    return runDoctorSingleStoreCli(rest.slice(1));
};
const runMergeIdentity = async (rest: string[]) => {
    const { runMergeIdentityCli } = await import("./commands/doctor-merge-identity");
    return runMergeIdentityCli(rest.slice(1));
};

export const DISPATCH: Readonly<Record<string, (rest: string[]) => Promise<number>>> = {
    setup: async (rest) => {
        const { runSetup } = await import("./commands/setup");
        return runSetup(rest);
    },
    doctor: async (rest) => {
        const { runDoctor } = await import("./commands/doctor");
        const rekeyV22DirIdentity = valueAfter(rest, "--rekey-v22-dir-identity");
        const report = valueAfter(rest, "--report");
        return runDoctor({
            force: rest.includes("--force"),
            fix: rest.includes("--fix"),
            issue: rest.includes("--issue") || report !== null,
            ...(report !== null ? { report } : {}),
            clear: rest.includes("--clear"),
            verbose: rest.includes("--verbose"),
            checkV22Backfill: rest.includes("--check-v22-backfill"),
            retryV22Backfill: rest.includes("--retry-v22-backfill"),
            ...(rekeyV22DirIdentity !== null ? { rekeyV22DirIdentity } : {}),
            argv: rest,
        });
    },
    "doctor store": runStore,
    "doctor store init": runStore,
    "doctor single-store": runSingleStore,
    "doctor single-store migrate": runSingleStore,
    "doctor single-store repair-history": runSingleStore,
    "doctor merge-identities": runMergeIdentity,
    "doctor merge-identity": runMergeIdentity,
    "doctor repair-db": async (rest) => {
        const { runRepairDbCli } = await import("./commands/doctor-repair-db");
        return runRepairDbCli(rest.slice(1));
    },
    "doctor git-fts-map": async (rest) => {
        const { runDoctorGitFtsMapCli } = await import("./commands/doctor-git-fts-map");
        return runDoctorGitFtsMapCli(rest.slice(1));
    },
    "doctor list-hidden-sessions": async () => {
        const { runListHiddenSessions } = await import("./commands/doctor-hidden-sessions");
        return runListHiddenSessions();
    },
    "doctor migrate": async (rest) => {
        const { runMigrateCli } = await import("./commands/migrate");
        return runMigrateCli(rest.slice(1));
    },
    "doctor migrate-session": async (rest) => {
        const { runMigrateSessionCli } = await import("./commands/migrate-session");
        return runMigrateSessionCli(rest.slice(1));
    },
    "doctor --prune-discovery": async (rest) => {
        const { runPruneDiscoveryCli } = await import("./commands/doctor-prune-discovery");
        return runPruneDiscoveryCli(rest);
    },
};
