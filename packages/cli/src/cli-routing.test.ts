import { expect, spyOn, test } from "bun:test";
import * as config from "@magic-context/core/config";
import { DISPATCH, main } from "./cli";
import * as doctor from "./commands/doctor";
import * as gitFtsMap from "./commands/doctor-git-fts-map";
import * as hiddenSessions from "./commands/doctor-hidden-sessions";
import * as mergeIdentity from "./commands/doctor-merge-identity";
import * as pruneDiscovery from "./commands/doctor-prune-discovery";
import * as repairDb from "./commands/doctor-repair-db";
import * as singleStore from "./commands/doctor-single-store";
import * as store from "./commands/doctor-store";
import * as migrate from "./commands/migrate";
import * as migrateSession from "./commands/migrate-session";
import * as setup from "./commands/setup";
import { COMMAND_HELP, HELP_OPTION } from "./lib/cli-help";
import * as preflight from "./lib/sqlite-preflight";

const doctorDefaults = {
    force: false,
    fix: false,
    issue: false,
    clear: false,
    verbose: false,
    checkV22Backfill: false,
    retryV22Backfill: false,
};

type Invocation = {
    path: string[];
    flags: string[];
    handler: string;
    args: (tail: string[]) => unknown[];
};

const passthrough = (tail: string[]) => [tail];
const keepWord = (word: string) => (tail: string[]) => [[word, ...tail]];

const doctorFlags = [
    "--harness",
    "opencode",
    "--force",
    "--fix",
    "--report",
    "diagnostics.md",
    "--clear",
    "--verbose",
    "--check-v22-backfill",
    "--retry-v22-backfill",
    "--rekey-v22-dir-identity",
    "/project",
];
const mergeFlags = ["--from", "dir:old", "--to", "git:new", "--apply", "--force"];

// These are runner inputs, not parser results: even invalid tails must reach
// the same runner unchanged so its existing validation still applies.
const invocations: Invocation[] = [
    {
        path: ["setup"],
        flags: ["--harness", "pi", "--dry-run"],
        handler: "setup",
        args: passthrough,
    },
    {
        path: ["doctor"],
        flags: doctorFlags,
        handler: "doctor",
        args: (tail) => [
            tail === doctorFlags
                ? {
                      force: true,
                      fix: true,
                      issue: true,
                      report: "diagnostics.md",
                      clear: true,
                      verbose: true,
                      checkV22Backfill: true,
                      retryV22Backfill: true,
                      rekeyV22DirIdentity: "/project",
                      argv: tail,
                  }
                : { ...doctorDefaults, argv: tail },
        ],
    },
    { path: ["doctor", "store"], flags: [], handler: "store", args: passthrough },
    { path: ["doctor", "store", "init"], flags: [], handler: "store", args: keepWord("init") },
    { path: ["doctor", "single-store"], flags: [], handler: "single-store", args: passthrough },
    {
        path: ["doctor", "single-store", "migrate"],
        flags: ["--dry-run", "--prefer-history", "ses_x=store"],
        handler: "single-store",
        args: keepWord("migrate"),
    },
    {
        path: ["doctor", "single-store", "repair-history"],
        flags: ["--from-backup", "/backup", "--apply"],
        handler: "single-store",
        args: keepWord("repair-history"),
    },
    {
        path: ["doctor", "merge-identities"],
        flags: mergeFlags,
        handler: "merge-identities",
        args: passthrough,
    },
    {
        path: ["doctor", "merge-identity"],
        flags: mergeFlags,
        handler: "merge-identities",
        args: passthrough,
    },
    { path: ["doctor", "repair-db"], flags: [], handler: "repair-db", args: passthrough },
    {
        path: ["doctor", "git-fts-map"],
        flags: ["--repair", "--backup-root", "/backup"],
        handler: "git-fts-map",
        args: passthrough,
    },
    {
        path: ["doctor", "list-hidden-sessions"],
        flags: [],
        handler: "list-hidden-sessions",
        args: () => [],
    },
    {
        path: ["doctor", "migrate"],
        flags: ["--from", "opencode", "--to", "pi", "--session", "ses_x", "--dry-run"],
        handler: "migrate",
        args: passthrough,
    },
    {
        path: ["doctor", "migrate-session"],
        flags: ["--session", "ses_x", "--to", "/project", "--dry-run"],
        handler: "migrate-session",
        args: passthrough,
    },
    {
        path: ["doctor", "--prune-discovery"],
        flags: ["--yes"],
        handler: "prune-discovery",
        args: keepWord("--prune-discovery"),
    },
];

function recordCli() {
    const calls: unknown[][] = [];
    const stdout: string[] = [];
    const stderr: string[] = [];
    const record =
        (handler: string) =>
        (...args: unknown[]) => {
            calls.push([handler, ...args]);
            return 0;
        };
    const spies = [
        spyOn(console, "log").mockImplementation((line) => stdout.push(line)),
        spyOn(console, "error").mockImplementation((line) => stderr.push(line)),
        spyOn(preflight, "runSqlitePreflight").mockImplementation(async () => {
            calls.push(["sqlite preflight"]);
            return true;
        }),
        spyOn(setup, "runSetup").mockImplementation(async (...args) => record("setup")(...args)),
        spyOn(doctor, "runDoctor").mockImplementation(async (...args) => record("doctor")(...args)),
        spyOn(store, "runDoctorStoreCli").mockImplementation(record("store")),
        spyOn(singleStore, "runDoctorSingleStoreCli").mockImplementation(record("single-store")),
        spyOn(mergeIdentity, "runMergeIdentityCli").mockImplementation(record("merge-identities")),
        spyOn(repairDb, "runRepairDbCli").mockImplementation(async (...args) => {
            record("repair-db")(...args);
            return 0;
        }),
        spyOn(gitFtsMap, "runDoctorGitFtsMapCli").mockImplementation(record("git-fts-map")),
        spyOn(hiddenSessions, "runListHiddenSessions").mockImplementation(
            record("list-hidden-sessions"),
        ),
        spyOn(migrate, "runMigrateCli").mockImplementation(async (...args) =>
            record("migrate")(...args),
        ),
        spyOn(migrateSession, "runMigrateSessionCli").mockImplementation(async (...args) =>
            record("migrate-session")(...args),
        ),
        spyOn(pruneDiscovery, "runPruneDiscoveryCli").mockImplementation(async (...args) =>
            record("prune-discovery")(...args),
        ),
    ];
    return {
        calls,
        stdout,
        stderr,
        restore: () => {
            for (const spy of spies.reverse()) spy.mockRestore();
        },
    };
}

test("dispatch preserves the runner and exact inputs for non-help invocations", async () => {
    const { calls, restore } = recordCli();

    async function check(argv: string[], code: number, expected: unknown[][]) {
        calls.length = 0;
        expect(await main(argv), JSON.stringify(argv)).toBe(code);
        expect(calls, JSON.stringify(argv)).toEqual(expected);
    }

    try {
        for (const { path, flags, handler, args } of invocations) {
            const tails = flags.length
                ? [[], flags, ["--json"], ["extra"]]
                : [[], ["--json"], ["extra"]];
            for (const tail of tails) {
                const preflights = path[0] === "doctor" ? [["sqlite preflight"]] : [];
                await check([...path, ...tail], 0, [...preflights, [handler, ...args(tail)]]);
            }
        }
        for (const tail of [
            ["--prune-discovery", "--yes", "-y"],
            ["--yes", "--prune-discovery", "-y"],
            ["--yes", "-y", "--prune-discovery"],
        ]) {
            await check(["doctor", ...tail], 0, [["sqlite preflight"], ["prune-discovery", tail]]);
        }
        await check(["doctor", "migrate", "--prune-discovery"], 0, [
            ["sqlite preflight"],
            ["migrate", ["--prune-discovery"]],
        ]);
        await check(["doctor", "--fix", "migrate"], 0, [
            ["sqlite preflight"],
            ["doctor", { ...doctorDefaults, fix: true, argv: ["--fix", "migrate"] }],
        ]);
        await check(["does-not-exist"], 1, []);
        await check([], 0, []);
    } finally {
        restore();
    }
});

test("every dispatched command has its own side-effect-free help", async () => {
    // Enumerate the runtime registry independently: walking only the help
    // table would never notice a new dispatch path with no help entry.
    const paths = Object.keys(DISPATCH).sort();
    expect(Object.keys(COMMAND_HELP).filter(Boolean).sort()).toEqual(paths);

    const { calls, stdout, stderr, restore } = recordCli();
    const configLoad = spyOn(config, "loadPluginConfig").mockImplementation(() => {
        throw new Error("Help must not load configuration");
    });
    try {
        for (const path of ["", ...paths, "help"]) {
            const helpPath = path === "help" ? "" : path;
            const help = COMMAND_HELP[helpPath];
            const words = path ? path.split(" ") : [];
            for (const flag of ["--help", "-h"]) {
                for (const tail of [[flag], ["--json", flag, "extra"]]) {
                    stdout.length = 0;
                    const argv = [...words, ...tail];
                    // The root has no command word; only a leading flag asks for root help.
                    if (!path && tail[0] !== flag) continue;
                    expect(await main(argv), JSON.stringify(argv)).toBe(0);
                    const lines = stdout.join("\n").split("\n");
                    const usage = ["Usage: magic-context", helpPath, help?.required, "[options]"]
                        .filter(Boolean)
                        .join(" ");
                    expect(lines[0], JSON.stringify(argv)).toBe(usage);
                    for (const option of [HELP_OPTION, ...Object.keys(help?.options ?? {})]) {
                        expect(
                            lines.some((line) => line.startsWith(`  ${option}  `)),
                            `${path}: ${option}`,
                        ).toBe(true);
                    }
                }
            }
        }
        for (const [words, children] of [
            [
                ["doctor"],
                ["single-store", "store", "--prune-discovery", "migrate", "merge-identities"],
            ],
            [["doctor", "store"], ["init"]],
            [
                ["doctor", "single-store"],
                ["migrate", "repair-history"],
            ],
        ] as const) {
            for (const flag of ["--help", "-h"]) {
                stdout.length = 0;
                stderr.length = 0;
                expect(await main([...words, "does-not-exist", flag])).toBe(1);
                expect(stderr).toEqual([`Unknown subcommand: ${words.join(" ")} does-not-exist`]);
                for (const child of children) expect(stdout[0]).toContain(`\n  ${child}  `);
            }
        }
        expect(calls).toEqual([]);
        expect(configLoad).not.toHaveBeenCalled();
    } finally {
        configLoad.mockRestore();
        restore();
    }
});

test("existing option refusals name the option and point to command help", async () => {
    const errors: string[] = [];
    const stderr = spyOn(console, "error").mockImplementation((line) => errors.push(line));
    const sqlite = spyOn(preflight, "runSqlitePreflight").mockResolvedValue(true);
    try {
        const results = [];
        for (const [path, status] of [
            ["doctor store", 1],
            ["doctor store init", 1],
            ["doctor single-store", 1],
            ["doctor single-store migrate", 1],
            ["doctor single-store repair-history", 1],
            ["doctor merge-identities", 1],
            ["doctor migrate", 1],
            ["doctor git-fts-map", 2],
            ["doctor --prune-discovery", 1],
        ] as const) {
            for (const option of ["--json", "--not-an-option"]) {
                errors.length = 0;
                const code = await main([...path.split(" "), option]).catch((error: unknown) => {
                    // The executable prints thrown errors and exits 1.
                    errors.push(error instanceof Error ? error.message : String(error));
                    return 1;
                });
                const text = errors.join("\n");
                results.push({
                    path,
                    option,
                    status,
                    code,
                    namesOption: text.includes(option),
                    pointsToHelp: text.includes(`magic-context ${path} --help`),
                });
            }
        }
        expect(results).toEqual(
            results.map(({ path, option, status }) => ({
                path,
                option,
                status,
                code: status,
                namesOption: true,
                pointsToHelp: true,
            })),
        );
    } finally {
        sqlite.mockRestore();
        stderr.mockRestore();
    }
});
