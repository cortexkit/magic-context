import { expect, spyOn, test } from "bun:test";
import * as config from "@magic-context/core/config";
import { DISPATCH, main } from "./cli";
import * as doctor from "./commands/doctor";
import * as gitFtsMap from "./commands/doctor-git-fts-map";
import * as hiddenSessions from "./commands/doctor-hidden-sessions";
import * as historyHeal from "./commands/doctor-history-heal";
import * as mergeIdentity from "./commands/doctor-merge-identity";
import * as projectIds from "./commands/doctor-project-ids";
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

// For valid invocations, check the exact inputs at the runner boundary.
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
        spyOn(projectIds, "runProjectIdsCli").mockImplementation(async (...args) =>
            record("project-ids")(...args),
        ),
        spyOn(historyHeal, "runHistoryHealCli").mockImplementation(record("history heal")),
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
    const { calls, stderr, restore } = recordCli();

    async function check(argv: string[], code: number, expected: unknown[][]) {
        calls.length = 0;
        expect(await main(argv), JSON.stringify(argv)).toBe(code);
        expect(calls, JSON.stringify(argv)).toEqual(expected);
    }

    async function refuse(argv: string[], code: number, message: string) {
        stderr.length = 0;
        await check(argv, code, []);
        expect(stderr[0], JSON.stringify(argv)).toContain(message);
    }

    try {
        for (const { path, flags, handler, args } of invocations) {
            const tails = flags.length
                ? [[], flags, ["--json"], ["extra"]]
                : [[], ["--json"], ["extra"]];
            for (const tail of tails) {
                const argv = [...path, ...tail];
                const name = path.join(" ");
                const usageCode = name === "doctor git-fts-map" ? 2 : 1;
                if (tail[0] === "--json") {
                    await refuse(argv, usageCode, `Unknown option: --json (magic-context ${name})`);
                    continue;
                }
                if (tail[0] === "extra") {
                    const message = ["doctor", "doctor store", "doctor single-store"].includes(name)
                        ? `Unknown subcommand: ${name} extra`
                        : `Unexpected argument: extra (magic-context ${name})`;
                    await refuse(argv, usageCode, message);
                    continue;
                }
                const preflights = path[0] === "doctor" ? [["sqlite preflight"]] : [];
                await check(argv, 0, [...preflights, [handler, ...args(tail)]]);
            }
        }
        for (const tail of [
            ["--prune-discovery", "--yes", "-y"],
            ["--yes", "--prune-discovery", "-y"],
            ["--yes", "-y", "--prune-discovery"],
        ]) {
            await check(["doctor", ...tail], 0, [["sqlite preflight"], ["prune-discovery", tail]]);
        }
        await refuse(
            ["doctor", "migrate", "--prune-discovery"],
            1,
            "Unknown option: --prune-discovery (magic-context doctor migrate)",
        );
        await refuse(
            ["doctor", "--fix", "migrate"],
            1,
            "Unexpected argument: migrate (magic-context doctor)",
        );
        await check(["does-not-exist"], 1, []);
        await check([], 0, []);
    } finally {
        restore();
    }
});

test("dispatches project cutover and standalone history repair without changing their inputs", async () => {
    const { calls, restore } = recordCli();
    try {
        for (const [prefix, args, handler] of [
            [["doctor", "project-ids"], ["plan", "--db", "/context.db"], "project-ids"],
            [["doctor", "project-ids"], ["apply", "--check", "/plan.json"], "project-ids"],
            [["doctor", "history", "heal"], ["plan", "--host-db", "/opencode.db"], "history heal"],
            [["doctor", "history", "heal"], ["apply", "--check", "/plan.json"], "history heal"],
        ] as const) {
            calls.length = 0;
            expect(await main([...prefix, ...args])).toBe(0);
            expect(calls).toEqual([["sqlite preflight"], [handler, args]]);
        }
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

test("every registered command refuses unknown options before doing work and accepts its listed options", async () => {
    const { calls, stdout, stderr, restore } = recordCli();
    const configLoad = spyOn(config, "loadPluginConfig");
    try {
        for (const path of [...Object.keys(COMMAND_HELP), "help"]) {
            const words = path ? path.split(" ") : [];
            const invocation = ["magic-context", ...words].join(" ");
            const status = path === "doctor git-fts-map" ? 2 : 1;
            for (const option of [
                "--definitely-not-an-option",
                "--definitely-not-an-option=typed",
                "--json",
            ]) {
                const argv = [...words, option];
                const label = JSON.stringify(argv);
                calls.length = stdout.length = stderr.length = 0;
                configLoad.mockClear();
                expect(await main(argv), label).toBe(status);
                expect(stderr, label).toEqual([
                    `Unknown option: ${option} (${invocation})`,
                    `Run \`${invocation} --help\` for usage.`,
                ]);
                expect(stdout, label).toEqual([]);
                expect(calls, label).toEqual([]);
                expect(configLoad, label).not.toHaveBeenCalled();
            }
            for (const label of [HELP_OPTION, ...Object.keys(COMMAND_HELP[path]?.options ?? {})]) {
                for (const spec of label.split(", ")) {
                    const [flag, placeholder] = spec.split(" ");
                    if (placeholder) {
                        const argv = [...words, flag, "-test-value"];
                        const context = JSON.stringify(argv);
                        calls.length = stdout.length = stderr.length = 0;
                        configLoad.mockClear();
                        expect(await main(argv), context).toBe(status);
                        const missing =
                            flag === "--report"
                                ? "--report needs a path"
                                : `Missing value for ${flag}`;
                        expect(stderr, context).toEqual([
                            `${missing} (${invocation})`,
                            `Run \`${invocation} --help\` for usage.`,
                            `If the value starts with a dash, write ${flag}=<value>.`,
                        ]);
                        expect(stdout, context).toEqual([]);
                        expect(calls, context).toEqual([]);
                        expect(configLoad, context).not.toHaveBeenCalled();
                    }
                    const forms = placeholder
                        ? [[flag, "test-value"], [`${flag}=--test-value`]]
                        : [[flag]];
                    for (const form of forms) {
                        const argv = [...words, ...form];
                        calls.length = stdout.length = stderr.length = 0;
                        expect(await main(argv), JSON.stringify(argv)).toBe(0);
                        expect(stderr, JSON.stringify(argv)).toEqual([]);
                        if (flag === "--help" || flag === "-h" || !path)
                            expect(stdout, JSON.stringify(argv)).not.toEqual([]);
                        else
                            expect(
                                calls[words[0] === "doctor" ? 1 : 0],
                                JSON.stringify(argv),
                            ).toBeDefined();
                    }
                }
            }
        }
    } finally {
        configLoad.mockRestore();
        restore();
    }
});

test("doctor refuses a bare harness word and shows the supported selector", async () => {
    const { calls, stdout, stderr, restore } = recordCli();
    const configLoad = spyOn(config, "loadPluginConfig");
    try {
        for (const [name, display] of [
            ["opencode", "OpenCode"],
            ["pi", "Pi"],
            ["omp", "Oh My Pi"],
        ]) {
            stdout.length = stderr.length = 0;
            expect(await main(["doctor", name])).toBe(1);
            expect(stderr).toEqual([
                `Unknown subcommand: doctor ${name}`,
                `To check ${display}, run: magic-context doctor --harness ${name}`,
            ]);
            for (const child of ["store", "single-store", "--prune-discovery", "migrate-session"])
                expect(stdout[0]).toContain(`\n  ${child}  `);

            stdout.length = stderr.length = 0;
            expect(await main(["doctor", "--harness", name, "--definitely-not-an-option"])).toBe(1);
            expect(stderr[0]).toBe(
                "Unknown option: --definitely-not-an-option (magic-context doctor)",
            );
            expect(stdout).toEqual([]);
        }
        expect(calls).toEqual([]);
        expect(configLoad).not.toHaveBeenCalled();
    } finally {
        configLoad.mockRestore();
        restore();
    }
});

test("missing report paths and extra root arguments are refused before dispatch", async () => {
    const { calls, stderr, stdout, restore } = recordCli();
    const configLoad = spyOn(config, "loadPluginConfig");
    try {
        for (const [argv, error, hint] of [
            [
                ["doctor", "--report"],
                "--report needs a path (magic-context doctor)",
                "magic-context doctor --help",
            ],
            [
                ["doctor", "--report="],
                "--report= needs a path (magic-context doctor)",
                "magic-context doctor --help",
            ],
            [
                ["--version", "--typo"],
                "Unknown option: --typo (magic-context)",
                "magic-context --help",
            ],
            [
                ["help", "--version"],
                "Unknown option: --version (magic-context help)",
                "magic-context --version",
            ],
        ] as const) {
            stderr.length = 0;
            expect(await main([...argv])).toBe(1);
            expect(stderr).toHaveLength(2);
            expect(stderr[0]).toBe(error);
            expect(stderr[1]).toContain(hint);
        }
        expect(calls).toEqual([]);
        expect(stdout).toEqual([]);
        expect(configLoad).not.toHaveBeenCalled();
    } finally {
        configLoad.mockRestore();
        restore();
    }
});

test("doctor refuses a separate dash-leading value but accepts it with equals", async () => {
    const { calls, stdout, stderr, restore } = recordCli();
    const configLoad = spyOn(config, "loadPluginConfig");
    try {
        for (const [path, flag, next, error] of [
            ["doctor", "--report", "--force", "--report needs a path"],
            ["doctor", "--report", "--prune-discovery", "--report needs a path"],
            [
                "doctor",
                "--rekey-v22-dir-identity",
                "--force",
                "Missing value for --rekey-v22-dir-identity",
            ],
            ["doctor migrate-session", "--session", "--dry-run", "Missing value for --session"],
        ] as const) {
            stderr.length = 0;
            expect(await main([...path.split(" "), flag, next])).toBe(1);
            expect(stderr).toEqual([
                `${error} (magic-context ${path})`,
                `Run \`magic-context ${path} --help\` for usage.`,
                `If the value starts with a dash, write ${flag}=<value>.`,
            ]);
        }
        expect(calls).toEqual([]);
        expect(stdout).toEqual([]);
        expect(configLoad).not.toHaveBeenCalled();

        for (const [flag, value, options] of [
            ["--report", "--force", { issue: true, report: "--force" }],
            ["--report", "--prune-discovery", { issue: true, report: "--prune-discovery" }],
            ["--rekey-v22-dir-identity", "--force", { rekeyV22DirIdentity: "--force" }],
        ] as const) {
            calls.length = stderr.length = 0;
            const tail = [`${flag}=${value}`];
            expect(await main(["doctor", ...tail])).toBe(0);
            expect(calls).toEqual([
                ["sqlite preflight"],
                ["doctor", { ...doctorDefaults, ...options, argv: tail }],
            ]);
            expect(stderr).toEqual([]);
        }
    } finally {
        configLoad.mockRestore();
        restore();
    }
});

test("migration and merge parsers require equals for dash-leading values", () => {
    expect(() =>
        migrate.parseMigrateArgs(["--from=opencode", "--session", "--dry-run", "--to=pi"]),
    ).toThrow("Missing value for --session");
    expect(migrate.parseMigrateArgs(["--from=opencode", "--session=--dry-run", "--to=pi"])).toEqual(
        {
            from: "opencode",
            session: "--dry-run",
            to: "pi",
        },
    );
    expect(() =>
        mergeIdentity.parseMergeIdentityArgs(["--from", "--apply", "--to=dir:destination"]),
    ).toThrow("--from requires a value");
    expect(
        mergeIdentity.parseMergeIdentityArgs(["--from=--apply", "--to=dir:destination"]),
    ).toMatchObject({
        from: "--apply",
        to: "dir:destination",
        dryRun: true,
        yes: false,
    });
});
