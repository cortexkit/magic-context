/**
 * GitHub issue 1154: on a machine with OpenCode 1 and OpenCode 2 installed,
 * `doctor --issue` attached a Magic Context log that was not the one the
 * user's OpenCode 2 sessions wrote. It took the host generation from the first
 * detected install only; OpenCode Desktop reports no version, an unknown
 * version counts as OpenCode 1, and only the OpenCode 1 log was read.
 *
 * Now the issue report reads both plugin logs (OpenCode 2 first), picks the
 * newest existing file as the primary log, and decides the generation of the
 * store-bound sections with `chooseOpenCodeHostGeneration`: a CLI version
 * first, then the OpenCode store on disk, then a stated guess.
 *
 * `collectDiagnostics` itself would probe the real PATH, run the real
 * `opencode --version` and read the real config and store, so these tests call
 * the exported pieces it is built from, against a virtual Windows install
 * table and temporary temp, storage and OpenCode data roots.
 */
import { afterEach, describe, expect, it } from "bun:test";
import { mkdirSync, readFileSync, rmSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { Database } from "@magic-context/core/shared/sqlite";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import {
    collectHistorianDumps,
    collectOpenCodeIssueLogs,
    type DiagnosticReport,
    readOpenCodeStoreGeneration,
} from "./diagnostics-opencode";
import { readLogLines } from "./log-lines";
import { bundleIssueReport } from "./logs-opencode";
import { type DetectDeps, detectOpenCodeInstallations } from "./opencode-detect";
import {
    chooseOpenCodeHostGeneration,
    describeOpenCodeHostChoice,
    describeOpenCodeInstallations,
} from "./opencode-helpers";

const roots: string[] = [];
afterEach(() => {
    for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

function scratchRoot(): string {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-issue-1154-"));
    roots.push(root);
    return root;
}

// A virtual Windows user profile. Paths are only compared, never opened.
const HOME = "/virtual/Users/reporter";
const APPDATA = `${HOME}/AppData/Roaming`;
const LOCALAPPDATA = `${HOME}/AppData/Local`;
/** OpenCode 1 installed with `npm i -g opencode-ai`, first on PATH. */
const OC1_NPM_SHIM = join(APPDATA, "npm", "opencode.cmd");
/** An OpenCode 2 CLI from the public installer. */
const OC2_STOCK_CLI = join(HOME, ".opencode", "bin", "opencode.exe");
/** OpenCode Desktop's "has run" marker and its GUI app. Desktop ships no CLI. */
const DESKTOP_SETTINGS = join(APPDATA, "ai.opencode.desktop", "opencode.settings");
const DESKTOP_APP = join(LOCALAPPDATA, "Programs", "OpenCode", "OpenCode.exe");

function windowsMachine(options: {
    executables: string[];
    files: string[];
    onPath: string | null;
}): Partial<DetectDeps> {
    const executables = new Set(options.executables);
    const files = new Set([...options.files, ...options.executables]);
    return {
        platform: "win32",
        home: HOME,
        env: { APPDATA, LOCALAPPDATA, USERPROFILE: HOME },
        exists: (path) => files.has(path),
        isExecutable: (path) => executables.has(path),
        onPath: () => options.onPath,
        realpath: (path) => path,
    };
}

/** Version each virtual CLI would print for `opencode --version`. */
const VERSIONS: Record<string, string> = {
    [OC1_NPM_SHIM]: "1.18.30",
    [OC2_STOCK_CLI]: "2.4.2",
};

const OC1_LINE =
    "[2026-03-01T09:00:00.000Z] [magic-context][ses_oc1old] transform scheduler: percentage=12.0% inputTokens=24000 cacheTtl=5m lastResponseTime=0 decision=defer";
const OC2_LINES = [
    "[2026-07-20T10:00:00.000Z] [magic-context][ses_oc2new] transform scheduler: percentage=71.2% inputTokens=142000 cacheTtl=5m lastResponseTime=1784541600000 decision=execute",
    "[2026-07-20T10:00:01.000Z] [magic-context][ses_oc2new] v2 usage: inputTokens=142000 contextLimit=200000 percentage=71 responseModel=anthropic/claude draftContextLimit=200000 pressure=current",
];

/**
 * Plugin logs as the two plugins write them (data-path.ts getMagicContextLogPath):
 * the OpenCode 1 plugin under `<tmp>/opencode/`, the OpenCode 2 plugin under
 * `<tmp>/opencode2/`. The OpenCode 1 log stopped growing when the user moved
 * to OpenCode 2, so it is also the older file on disk.
 */
function writeBothHostLogs(
    oc1Lines: string[] = [OC1_LINE],
    oc2Lines: string[] = OC2_LINES,
): { tempDir: string; storageDir: string; oc1Log: string; oc2Log: string } {
    const root = scratchRoot();
    const tempDir = join(root, "Temp");
    const storageDir = join(root, "storage");
    const oc1Log = join(tempDir, "opencode", "magic-context", "magic-context.log");
    const oc2Log = join(tempDir, "opencode2", "magic-context", "magic-context.log");
    for (const path of [oc1Log, oc2Log]) mkdirSync(dirname(path), { recursive: true });
    writeFileSync(oc1Log, `${oc1Lines.join("\n")}\n`);
    writeFileSync(oc2Log, `${oc2Lines.join("\n")}\n`);
    utimesSync(oc1Log, new Date("2026-03-01T09:00:00Z"), new Date("2026-03-01T09:00:00Z"));
    utimesSync(oc2Log, new Date("2026-07-20T10:00:01Z"), new Date("2026-07-20T10:00:01Z"));
    return { tempDir, storageDir, oc1Log, oc2Log };
}

type StoreKind = "v1" | "v2-native" | "v2-converted";

/**
 * An OpenCode store under a scratch data home, with only the tables that tell
 * the generations apart. A store OpenCode 2 converted from OpenCode 1 keeps
 * the v1 `message`/`part` tables beside its own `session_message`/`session_v2`.
 */
function writeOpenCodeStore(kind: StoreKind): string {
    const dataHome = join(scratchRoot(), "data");
    const dataDir = join(dataHome, "opencode");
    mkdirSync(dataDir, { recursive: true });
    const db = new Database(join(dataDir, "opencode.db"));
    try {
        const v1 = ["session", "message", "part"];
        const v2 = ["session_message", "session_v2"];
        const tables = kind === "v1" ? v1 : kind === "v2-native" ? v2 : [...v1, ...v2];
        for (const table of tables) db.exec(`CREATE TABLE ${table} (id TEXT PRIMARY KEY)`);
    } finally {
        db.close();
    }
    return dataHome;
}

/** The store probe `collectDiagnostics` uses, pointed at a scratch data home only. */
function storeAt(dataHome: string | null): () => ReturnType<typeof readOpenCodeStoreGeneration> {
    const home = dataHome ?? join(scratchRoot(), "empty-data");
    return () => readOpenCodeStoreGeneration({ dataHome: home, env: {} });
}

/** The install detection, host choice and log choice `collectDiagnostics` runs. */
async function issueChoice(
    machine: Partial<DetectDeps>,
    paths: { tempDir: string; storageDir: string },
    readStore: () => ReturnType<typeof readOpenCodeStoreGeneration>,
) {
    const opencodeInstallations = describeOpenCodeInstallations(
        detectOpenCodeInstallations(machine),
        { getVersion: (binary) => VERSIONS[binary] ?? null },
    );
    const host = await chooseOpenCodeHostGeneration(opencodeInstallations, readStore);
    const { logFiles, primaryLog } = collectOpenCodeIssueLogs({ ...paths, override: null });
    return { opencodeInstallations, host, logFiles, primaryLog };
}

function neverReadStore(): never {
    throw new Error("a CLI version decides here; the store must not be read");
}

describe("issue 1154: doctor --issue with OpenCode 1 and OpenCode 2 installed", () => {
    it("reads the OpenCode 2 log when an OpenCode 1 CLI is first on PATH and OpenCode 2 runs as Desktop", async () => {
        const paths = writeBothHostLogs();
        const machine = windowsMachine({
            executables: [OC1_NPM_SHIM],
            files: [DESKTOP_SETTINGS, DESKTOP_APP],
            onPath: OC1_NPM_SHIM,
        });

        const choice = await issueChoice(machine, paths, neverReadStore);

        expect(
            choice.opencodeInstallations.map((install) => [install.kind, install.version]),
        ).toEqual([
            ["cli", "1.18.30"],
            ["desktop", "unknown"],
            ["desktop", "unknown"],
        ]);
        // The only CLI with a version is OpenCode 1, so the store-bound
        // sections stay on it, and the report says which CLI decided.
        expect(choice.host).toMatchObject({ generation: "v1", source: "cli" });
        expect(describeOpenCodeHostChoice(choice.host)).toBe("OpenCode 1.18.30 CLI");
        // Both logs are read whatever the generation, OpenCode 2 first.
        expect(choice.logFiles[0]?.path).toBe(paths.oc2Log);
        expect(choice.logFiles.map((file) => file.path)).toContain(paths.oc1Log);
        expect(choice.primaryLog.path).toBe(paths.oc2Log);
        const attached = readLogLines(choice.logFiles).join("\n");
        expect(attached).toContain("v2 usage:");
        expect(attached).toContain("ses_oc2new");
        expect(attached).toContain("ses_oc1old");
    });

    it("takes OpenCode 2 from a converted store for a Desktop-only install, and says so", async () => {
        const paths = writeBothHostLogs();
        const machine = windowsMachine({
            executables: [],
            files: [DESKTOP_SETTINGS, DESKTOP_APP],
            onPath: null,
        });

        const choice = await issueChoice(
            machine,
            paths,
            storeAt(writeOpenCodeStore("v2-converted")),
        );

        expect(choice.opencodeInstallations[0]).toMatchObject({
            kind: "desktop",
            version: "unknown",
        });
        expect(choice.host).toMatchObject({
            generation: "v2",
            source: "store",
            noVersion: "desktop",
            host: null,
        });
        expect(describeOpenCodeHostChoice(choice.host)).toBe(
            "OpenCode 2 (from the OpenCode store, because OpenCode Desktop does not report its version)",
        );
        expect(choice.primaryLog.path).toBe(paths.oc2Log);
        expect(readLogLines(choice.logFiles).join("\n")).toContain("v2 usage:");
    });

    it("says it guessed OpenCode 1 for a Desktop-only install with no readable store", async () => {
        const paths = writeBothHostLogs();
        const machine = windowsMachine({
            executables: [],
            files: [DESKTOP_SETTINGS],
            onPath: null,
        });

        const choice = await issueChoice(machine, paths, storeAt(null));

        expect(choice.host).toMatchObject({ generation: "v1", source: "guess" });
        expect(describeOpenCodeHostChoice(choice.host)).toBe(
            "OpenCode 1 (a guess: OpenCode Desktop does not report its version, and no readable OpenCode store shows which version wrote it)",
        );
        // The log choice does not depend on the guess.
        expect(choice.primaryLog.path).toBe(paths.oc2Log);
    });

    it("prefers an OpenCode 2 CLI installed behind an OpenCode 1 CLI that PATH finds first", async () => {
        const paths = writeBothHostLogs();
        const machine = windowsMachine({
            executables: [OC1_NPM_SHIM, OC2_STOCK_CLI],
            files: [DESKTOP_SETTINGS],
            onPath: OC1_NPM_SHIM,
        });

        const choice = await issueChoice(machine, paths, neverReadStore);

        expect(choice.host).toMatchObject({
            generation: "v2",
            source: "cli",
            version: "2.4.2",
            shadowedVersion: "1.18.30",
            host: { path: OC2_STOCK_CLI },
        });
        expect(describeOpenCodeHostChoice(choice.host)).toBe(
            "OpenCode 2.4.2 CLI (an OpenCode 1.18.30 CLI comes first on PATH)",
        );
        expect(choice.primaryLog.path).toBe(paths.oc2Log);
        expect(readLogLines(choice.logFiles).join("\n")).toContain("v2 usage:");
    });

    it("reads the OpenCode 2 log first when the first install is an OpenCode 2 CLI", async () => {
        const paths = writeBothHostLogs();
        const machine = windowsMachine({
            executables: [OC2_STOCK_CLI, OC1_NPM_SHIM],
            files: [],
            onPath: OC2_STOCK_CLI,
        });

        const choice = await issueChoice(machine, paths, neverReadStore);

        expect(choice.host).toMatchObject({ generation: "v2", source: "cli", version: "2.4.2" });
        expect(describeOpenCodeHostChoice(choice.host)).toBe("OpenCode 2.4.2 CLI");
        expect(choice.logFiles[0]?.path).toBe(paths.oc2Log);
        expect(choice.primaryLog.path).toBe(paths.oc2Log);
        expect(readLogLines(choice.logFiles).join("\n")).toContain("v2 usage:");
    });

    it("picks the newest existing log as primary, not the first in list order", () => {
        const paths = writeBothHostLogs();
        // The user went back to OpenCode 1: its log is now the newer file.
        utimesSync(
            paths.oc1Log,
            new Date("2026-08-01T00:00:00Z"),
            new Date("2026-08-01T00:00:00Z"),
        );

        const { logFiles, primaryLog } = collectOpenCodeIssueLogs({ ...paths, override: null });

        expect(logFiles[0]?.path).toBe(paths.oc2Log);
        expect(primaryLog.path).toBe(paths.oc1Log);
    });

    it("merges lines from both logs in time order", () => {
        const paths = writeBothHostLogs(
            [
                "[2026-07-20T09:00:00.000Z] [magic-context][ses_oc1] oc1 first",
                "[2026-07-20T09:00:02.000Z] [magic-context][ses_oc1] oc1 third",
            ],
            [
                "[2026-07-20T09:00:01.000Z] [magic-context][ses_oc2] oc2 second",
                "[2026-07-20T09:00:03.000Z] [magic-context][ses_oc2] oc2 fourth",
            ],
        );

        const { logFiles } = collectOpenCodeIssueLogs({ ...paths, override: null });

        expect(readLogLines(logFiles)).toEqual([
            "[2026-07-20T09:00:00.000Z] [magic-context][ses_oc1] oc1 first",
            "[2026-07-20T09:00:01.000Z] [magic-context][ses_oc2] oc2 second",
            "[2026-07-20T09:00:02.000Z] [magic-context][ses_oc1] oc1 third",
            "[2026-07-20T09:00:03.000Z] [magic-context][ses_oc2] oc2 fourth",
        ]);
    });
});

describe("issue 1154: OpenCode store generation for hosts without a version", () => {
    it("reads each store shape as the generation that wrote it", async () => {
        expect(await storeAt(writeOpenCodeStore("v1"))()).toBe("v1");
        expect(await storeAt(writeOpenCodeStore("v2-native"))()).toBe("v2");
        // A converted store keeps the v1 tables but was written by OpenCode 2.
        expect(await storeAt(writeOpenCodeStore("v2-converted"))()).toBe("v2");
        expect(await storeAt(null)()).toBe("unknown");
    });

    it("decides OpenCode 1 from an OpenCode 1 store", async () => {
        const host = await chooseOpenCodeHostGeneration(
            describeOpenCodeInstallations(
                detectOpenCodeInstallations(
                    windowsMachine({ executables: [], files: [DESKTOP_APP], onPath: null }),
                ),
                { getVersion: () => null },
            ),
            storeAt(writeOpenCodeStore("v1")),
        );
        expect(host).toMatchObject({ generation: "v1", source: "store", noVersion: "desktop" });
    });
});

describe("issue 1154: historian dumps from both OpenCode plugins", () => {
    it("lists session dumps under both the opencode2 and the opencode historian roots", () => {
        const root = scratchRoot();
        const oc2Root = join(root, "opencode2", "magic-context", "historian");
        const oc1Root = join(root, "opencode", "magic-context", "historian");
        mkdirSync(join(oc2Root, "ses_oc2new"), { recursive: true });
        mkdirSync(join(oc1Root, "ses_oc1old"), { recursive: true });
        writeFileSync(join(oc2Root, "ses_oc2new", "dump.xml"), "<output></output>");
        writeFileSync(join(oc1Root, "ses_oc1old", "dump.xml"), "<output></output>");
        writeFileSync(join(oc1Root, "legacy.xml"), "<output></output>");

        const dumps = collectHistorianDumps([], [oc2Root, oc1Root]);

        expect(dumps.sessionDumps.dirs).toEqual([oc2Root, oc1Root]);
        expect(dumps.sessionDumps.count).toBe(2);
        expect(dumps.sessionDumps.sessions.map((session) => session.sessionId).sort()).toEqual([
            "ses_oc1old",
            "ses_oc2new",
        ]);
        expect(dumps.legacyDumps).toMatchObject({ dirs: [oc2Root, oc1Root], count: 1 });
    });
});

describe("issue 1154: the issue body names the OpenCode host", () => {
    it("shows a Desktop install with no version, and how the host was chosen", async () => {
        const root = scratchRoot();
        const paths = writeBothHostLogs();
        const { logFiles, primaryLog } = collectOpenCodeIssueLogs({ ...paths, override: null });
        const report: DiagnosticReport = {
            timestamp: "2026-07-20T10:05:00.000Z",
            platform: "win32",
            arch: "x64",
            nodeVersion: "v24.0.0",
            pluginVersion: "0.49.152",
            opencodeInstalled: true,
            opencodeInstallKind: "desktop",
            opencodeVersion: null,
            opencodeInstallations: [],
            openCodeHost: {
                generation: "v2",
                source: "store",
                version: null,
                shadowedVersion: null,
                noVersion: "desktop",
            },
            configPaths: {
                configDir: join(root, "config"),
                opencodeConfig: join(root, "config", "opencode.jsonc"),
                opencodeConfigFormat: "jsonc",
                magicContextConfig: join(root, "config", "magic-context.jsonc"),
                tuiConfig: join(root, "config", "tui.jsonc"),
                tuiConfigFormat: "jsonc",
                omoConfig: null,
            },
            opencodeConfigHasPlugin: true,
            tuiConfigHasPlugin: true,
            magicContextConfig: { exists: true, flags: {} },
            pluginCache: { path: join(root, "cache") },
            storageDir: { path: join(root, "storage"), exists: true, contextDbSizeBytes: 0 },
            conflicts: {
                hasConflict: false,
                reasons: [],
                compactionEnabled: true,
                nativeCompaction: { auto: false, prune: false },
            },
            logFile: { path: primaryLog.path, exists: true, sizeKb: primaryLog.sizeKb },
            logFiles,
            recentSessions: { available: true, rows: [] },
            historianDumps: {
                sessionDumps: { dir: root, count: 0, sessionCount: 0, sessions: [] },
                byProject: [],
                legacyDumps: { dir: root, count: 0, recent: [] },
            },
            historianFailures: { available: true, rows: [] },
            historianRuns: { available: true, rows: [] },
        };

        const bundled = await bundleIssueReport(report, "description", "title", null, {
            outputPath: join(root, "issue.md"),
        });
        const body = readFileSync(bundled.path, "utf8");

        expect(body).toContain("- OpenCode: Desktop (version unknown)");
        expect(body).not.toContain("OpenCode: not installed");
        expect(body).toContain(
            "- OpenCode host: OpenCode 2 (from the OpenCode store, because OpenCode Desktop does not report its version)",
        );
        expect(body).toContain("v2 usage:");
    });
});
