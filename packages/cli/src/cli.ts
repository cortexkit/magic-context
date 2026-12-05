import { createRequire } from "node:module";
import { loadPluginConfig } from "@magic-context/core/config";
import { setStoragePrivatePermissionEnforcement } from "@magic-context/core/shared/storage-permissions";
import { HARNESS_NAMES, isHarnessKind } from "./adapters/types";
import { COMMAND_HELP, childCommands, hasHelpFlag, helpHint, renderHelp } from "./lib/cli-help";
import { commandTokens, findOption } from "./lib/cli-options";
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

const pruneSelector = "--prune-discovery";

function unknownSubcommand(path: string, word: string, suggestHarness: boolean): number {
    console.error(`Unknown subcommand: ${path} ${word}`);
    if (suggestHarness && path === "doctor" && isHarnessKind(word)) {
        console.error(
            `To check ${HARNESS_NAMES[word]}, run: magic-context doctor --harness ${word}`,
        );
    }
    console.log(renderHelp(path));
    return 1;
}

function checkOptions(path: string, args: string[]): number | undefined {
    let remainingPositionals = COMMAND_HELP[path]?.positionals ?? 0;
    for (const token of commandTokens(path, args)) {
        let error: string;
        switch (token.kind) {
            case "unknown":
                error = `Unknown option: ${token.raw}`;
                break;
            case "argument":
                if (remainingPositionals-- > 0) continue;
                error = `Unexpected argument: ${token.raw}`;
                break;
            case "switch-value":
                error = `Option does not take a value: ${token.raw}`;
                break;
            case "option":
                if (!token.takesValue || token.value) continue;
                error =
                    token.name === "--report"
                        ? `${token.raw} needs a path`
                        : `Missing value for ${token.raw}`;
                break;
        }
        const invocation = path ? `magic-context ${path}` : "magic-context";
        console.error(`${error} (${invocation})`);
        const versionHint = path === "help" && ["--version", "-v"].includes(token.raw);
        console.error(
            `${helpHint(path)}${versionHint ? " `magic-context --version` prints the version." : ""}`,
        );
        if (token.kind === "option" && token.followedByDash) {
            console.error(`If the value starts with a dash, write ${token.name}=<value>.`);
        }
        // Preserve the git-fts-map exit status that callers already get for invalid arguments.
        return path === "doctor git-fts-map" ? 2 : 1;
    }
    return undefined;
}

export async function main(argv: string[] = process.argv.slice(2)): Promise<number> {
    const [command, ...rest] = argv;
    if (command === undefined || hasHelpFlag([command])) {
        console.log(renderHelp(""));
        return 0;
    }
    if (command === "help") {
        if (!hasHelpFlag(rest)) {
            const code = checkOptions("help", rest);
            if (code !== undefined) return code;
        }
        console.log(renderHelp(""));
        return 0;
    }

    const [namedPath, depth] = matchCommand(argv);
    if (!namedPath) {
        if (command.startsWith("-")) {
            const code = checkOptions("", argv);
            if (code !== undefined) return code;
            console.log(getVersion());
            return 0;
        }
        console.error(`Unknown command: ${command}`);
        console.log(renderHelp(""));
        return 1;
    }

    const tail = argv.slice(depth);
    const next = tail[0];
    const unknownChild = next && !next.startsWith("-") && childCommands(namedPath).length > 0;
    // Help must not load configuration, probe SQLite, or import a runner.
    if (hasHelpFlag(rest)) {
        if (unknownChild) return unknownSubcommand(namedPath, next, false);
        console.log(
            renderHelp(
                namedPath === "doctor" && rest.includes(pruneSelector)
                    ? `doctor ${pruneSelector}`
                    : namedPath,
            ),
        );
        return 0;
    }
    if (unknownChild) return unknownSubcommand(namedPath, next, true);

    // A selector after a missing value must not hide that error on the default doctor.
    const selectorOrMissingValue =
        namedPath === "doctor"
            ? commandTokens(namedPath, tail).find(
                  (token) =>
                      (token.kind === "unknown" && token.raw === pruneSelector) ||
                      (token.kind === "option" && token.takesValue && !token.value),
              )
            : undefined;
    const path = selectorOrMissingValue?.kind === "unknown" ? `doctor ${pruneSelector}` : namedPath;
    const code = checkOptions(path, tail);
    if (code !== undefined) return code;

    try {
        setStoragePrivatePermissionEnforcement(
            loadPluginConfig(process.cwd()).storage.enforce_private_permissions,
        );
        // Await here, inside the try: returning the command's promise directly
        // would let a cancelled prompt reject past this handler, so the
        // process-level handler printed "Cancelled." again and exited 1.
        if (command === "doctor" && !(await runSqlitePreflight())) return 1;
        return await DISPATCH[path](rest);
    } catch (error) {
        if (isPromptCancelledError(error)) return 0;
        throw error;
    }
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
const runProjectIds = async (rest: string[]) => {
    const { runProjectIdsCli } = await import("./commands/doctor-project-ids");
    return runProjectIdsCli(rest.slice(1));
};
const runHistoryHeal = async (rest: string[]) => {
    const { runHistoryHealCli } = await import("./commands/doctor-history-heal");
    return runHistoryHealCli(rest.slice(2));
};
const requireChild = (path: string) => async () => {
    console.error(helpHint(path));
    return 1;
};

export const DISPATCH: Readonly<Record<string, (rest: string[]) => Promise<number>>> = {
    setup: async (rest) => {
        const { runSetup } = await import("./commands/setup");
        return runSetup(rest);
    },
    doctor: async (rest) => {
        const { runDoctor } = await import("./commands/doctor");
        const options = commandTokens("doctor", rest);
        const has = (name: string) => Boolean(findOption(options, name));
        const rekeyV22DirIdentity = findOption(options, "--rekey-v22-dir-identity")?.value;
        const report = findOption(options, "--report")?.value;
        return runDoctor({
            force: has("--force"),
            fix: has("--fix"),
            issue: has("--issue") || report !== undefined,
            ...(report !== undefined ? { report } : {}),
            clear: has("--clear"),
            verbose: has("--verbose"),
            checkV22Backfill: has("--check-v22-backfill"),
            retryV22Backfill: has("--retry-v22-backfill"),
            ...(rekeyV22DirIdentity !== undefined ? { rekeyV22DirIdentity } : {}),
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
    "doctor project-ids": requireChild("doctor project-ids"),
    "doctor project-ids plan": runProjectIds,
    "doctor project-ids apply": runProjectIds,
    "doctor history": requireChild("doctor history"),
    "doctor history heal": requireChild("doctor history heal"),
    "doctor history heal plan": runHistoryHeal,
    "doctor history heal apply": runHistoryHeal,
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
