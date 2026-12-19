/**
 * Reproduction for GitHub issue 1154: on a machine with OpenCode 1 and
 * OpenCode 2 installed, `doctor --issue` attached a Magic Context log that was
 * not the one the user's OpenCode 2 sessions wrote.
 *
 * `collectDiagnostics` (diagnostics-opencode.ts) chooses the log in four
 * steps: detect every OpenCode install, probe each CLI's version, take the
 * host generation from the FIRST install only, then read the logs of that
 * generation. Calling `collectDiagnostics` itself would probe the real PATH,
 * run the real `opencode --version` and read the real config, so this test
 * runs the same exported functions in the same order against a virtual
 * Windows install table and a temporary temp/storage root. `issueLogChoice`
 * below mirrors the lines in `collectDiagnostics` that pick the log.
 *
 * These tests pin the CURRENT behaviour: they pass while doctor still picks
 * the OpenCode 1 log, and are meant to be inverted by whoever changes it.
 */
import { afterEach, describe, expect, it } from "bun:test";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { openCodeHostGenerationFromVersion } from "@magic-context/core/shared/opencode-db-path";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import { openCodeIssueLogHarnesses } from "./diagnostics-opencode";
import { inspectMagicContextLogs, readLogLines } from "./log-lines";
import { type DetectDeps, detectOpenCodeInstallations } from "./opencode-detect";
import { describeOpenCodeInstallations, selectOpenCodeStoreHost } from "./opencode-helpers";

const roots: string[] = [];
afterEach(() => {
    for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

// A virtual Windows user profile. Paths are only compared, never opened.
const HOME = "/virtual/Users/reporter";
const APPDATA = `${HOME}/AppData/Roaming`;
const LOCALAPPDATA = `${HOME}/AppData/Local`;
/** OpenCode 1 installed with `npm i -g opencode-ai`, first on PATH. */
const OC1_NPM_SHIM = join(APPDATA, "npm", "opencode.cmd");
/** An OpenCode 2 CLI from the public installer (not on PATH here). */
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

/**
 * Plugin logs as the two plugins write them (data-path.ts getMagicContextLogPath):
 * the OpenCode 1 plugin under `<tmp>/opencode/`, the OpenCode 2 plugin under
 * `<tmp>/opencode2/`. The OpenCode 1 log stopped growing when the user moved
 * to OpenCode 2; the OpenCode 2 log holds the sessions the issue is about,
 * with OpenCode-2-only lines like `v2 usage:`.
 */
function writeBothHostLogs(): { tempDir: string; storageDir: string; oc2Log: string } {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-issue-1154-"));
    roots.push(root);
    const tempDir = join(root, "Temp");
    const storageDir = join(root, "storage");
    const oc1Log = join(tempDir, "opencode", "magic-context", "magic-context.log");
    const oc2Log = join(tempDir, "opencode2", "magic-context", "magic-context.log");
    for (const path of [oc1Log, oc2Log]) mkdirSync(dirname(path), { recursive: true });
    writeFileSync(
        oc1Log,
        "[2026-03-01T09:00:00.000Z] [magic-context][ses_oc1old] transform scheduler: percentage=12.0% inputTokens=24000 cacheTtl=5m lastResponseTime=0 decision=defer\n",
    );
    writeFileSync(
        oc2Log,
        [
            "[2026-07-20T10:00:00.000Z] [magic-context][ses_oc2new] transform scheduler: percentage=71.2% inputTokens=142000 cacheTtl=5m lastResponseTime=1784541600000 decision=execute",
            "[2026-07-20T10:00:01.000Z] [magic-context][ses_oc2new] v2 usage: inputTokens=142000 contextLimit=200000 percentage=71 responseModel=anthropic/claude draftContextLimit=200000 pressure=current",
            "",
        ].join("\n"),
    );
    return { tempDir, storageDir, oc2Log };
}

/** Mirrors the log choice in `collectDiagnostics` (diagnostics-opencode.ts). */
function issueLogChoice(
    machine: Partial<DetectDeps>,
    paths: { tempDir: string; storageDir: string },
) {
    const opencodeInstallations = describeOpenCodeInstallations(
        detectOpenCodeInstallations(machine),
        { getVersion: (binary) => VERSIONS[binary] ?? null },
    );
    const activeInstallation = opencodeInstallations[0];
    const hostGeneration = openCodeHostGenerationFromVersion(activeInstallation?.version);
    const logFiles = openCodeIssueLogHarnesses(hostGeneration)
        .flatMap((harness) => inspectMagicContextLogs(harness, { ...paths, override: null }))
        .filter((file, index, all) => all.findIndex((other) => other.path === file.path) === index);
    const primaryLog = logFiles.find((file) => file.exists) ?? logFiles[0];
    return { opencodeInstallations, hostGeneration, logFiles, primaryLog };
}

describe("issue 1154: doctor --issue log choice with OpenCode 1 and OpenCode 2 installed", () => {
    it("reads the OpenCode 1 log when an OpenCode 1 CLI is first on PATH and OpenCode 2 runs as Desktop", () => {
        const paths = writeBothHostLogs();
        const machine = windowsMachine({
            executables: [OC1_NPM_SHIM],
            files: [DESKTOP_SETTINGS, DESKTOP_APP],
            onPath: OC1_NPM_SHIM,
        });

        const choice = issueLogChoice(machine, paths);

        // Desktop is detected, but as a version-less install behind the CLI.
        expect(
            choice.opencodeInstallations.map((install) => [install.kind, install.version]),
        ).toEqual([
            ["cli", "1.18.30"],
            ["desktop", "unknown"],
            ["desktop", "unknown"],
        ]);
        expect(choice.hostGeneration).toBe("v1");
        expect(choice.logFiles.some((file) => file.path.includes("opencode2"))).toBe(false);
        expect(choice.primaryLog.path).toBe(
            join(paths.tempDir, "opencode", "magic-context", "magic-context.log"),
        );
        const attached = readLogLines(choice.logFiles).join("\n");
        expect(attached).toContain("ses_oc1old");
        expect(attached).not.toContain("v2 usage:");
        expect(attached).not.toContain("ses_oc2new");

        // The OpenCode 2 log is on disk at the path the same reader would find.
        expect(
            inspectMagicContextLogs("opencode2", { ...paths, override: null }).find(
                (file) => file.exists,
            )?.path,
        ).toBe(paths.oc2Log);
    });

    it("reads no OpenCode 2 log for a Desktop-only OpenCode 2 install, because Desktop has no version", () => {
        const paths = writeBothHostLogs();
        const machine = windowsMachine({
            executables: [],
            files: [DESKTOP_SETTINGS, DESKTOP_APP],
            onPath: null,
        });

        const choice = issueLogChoice(machine, paths);

        expect(choice.opencodeInstallations[0]).toMatchObject({
            kind: "desktop",
            version: "unknown",
        });
        expect(choice.hostGeneration).toBe("v1");
        expect(choice.logFiles.some((file) => file.path.includes("opencode2"))).toBe(false);
        expect(readLogLines(choice.logFiles).join("\n")).not.toContain("v2 usage:");
    });

    it("reads the OpenCode 1 log even when an OpenCode 2 CLI is installed behind it, unlike plain doctor's store host", () => {
        const paths = writeBothHostLogs();
        const machine = windowsMachine({
            executables: [OC1_NPM_SHIM, OC2_STOCK_CLI],
            files: [DESKTOP_SETTINGS],
            onPath: OC1_NPM_SHIM,
        });

        const choice = issueLogChoice(machine, paths);

        // Plain doctor's store-host selection finds the OpenCode 2 CLI ...
        expect(
            selectOpenCodeStoreHost(
                choice.opencodeInstallations,
                openCodeHostGenerationFromVersion,
            ),
        ).toMatchObject({ host: { path: OC2_STOCK_CLI, version: "2.4.2" }, shadowed: true });
        // ... but the issue report keys its log choice on the first install only.
        expect(choice.hostGeneration).toBe("v1");
        expect(choice.logFiles.some((file) => file.path.includes("opencode2"))).toBe(false);
        expect(readLogLines(choice.logFiles).join("\n")).not.toContain("v2 usage:");
    });

    it("reads the OpenCode 2 log first when the first install is an OpenCode 2 CLI", () => {
        const paths = writeBothHostLogs();
        const machine = windowsMachine({
            executables: [OC2_STOCK_CLI, OC1_NPM_SHIM],
            files: [],
            onPath: OC2_STOCK_CLI,
        });

        const choice = issueLogChoice(machine, paths);

        expect(choice.hostGeneration).toBe("v2");
        expect(choice.primaryLog.path).toBe(paths.oc2Log);
        expect(readLogLines(choice.logFiles).join("\n")).toContain("v2 usage:");
    });
});
