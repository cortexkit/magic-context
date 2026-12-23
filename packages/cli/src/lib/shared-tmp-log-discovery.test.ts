import { afterEach, beforeEach, describe, expect, it, mock, spyOn } from "bun:test";
import { mkdirSync, rmSync, symlinkSync, utimesSync, writeFileSync } from "node:fs";
import * as os from "node:os";
import { dirname, join } from "node:path";
import { getMagicContextStorageDir } from "@magic-context/core/shared/data-path";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import { collectHistorianDumps, collectOpenCodeIssueLogs } from "./diagnostics-opencode";
import { collectPiHistorianDumps } from "./diagnostics-pi";
import { isOwnFile } from "./file-ownership";
import { scanHistorianDumpFiles } from "./historian-dump-dirs";
import { getMagicContextLogPaths, inspectMagicContextLogs, readLogLines } from "./log-lines";

const ENV_KEYS = [
    "TMPDIR",
    "XDG_DATA_HOME",
    "MAGIC_CONTEXT_TEST_DATA_DIR",
    "MAGIC_CONTEXT_LOG_PATH",
] as const;

let savedEnv: Record<string, string | undefined>;
let root: string;
let tempDir: string;
let storageDir: string;

function writeLog(path: string, text: string, isoTime: string): string {
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, `${text}\n`, "utf8");
    const when = new Date(isoTime);
    utimesSync(path, when, when);
    return path;
}

function writeDump(path: string, isoTime: string): void {
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, "<output></output>\n", "utf8");
    const when = new Date(isoTime);
    utimesSync(path, when, when);
}

describe("doctor discovery with per-account fallback folders", () => {
    beforeEach(() => {
        savedEnv = Object.fromEntries(ENV_KEYS.map((key) => [key, process.env[key]]));
        root = createTestTempDirFromPath(join(os.tmpdir(), "mc-doctor-fallback-"));
        tempDir = join(root, "tmp");
        const dataHome = join(root, "data");
        mkdirSync(tempDir, { recursive: true });
        process.env.TMPDIR = tempDir;
        process.env.XDG_DATA_HOME = dataHome;
        process.env.MAGIC_CONTEXT_TEST_DATA_DIR = dataHome;
        delete process.env.MAGIC_CONTEXT_LOG_PATH;
        storageDir = getMagicContextStorageDir();
        spyOn(os, "tmpdir").mockImplementation(() => tempDir);
    });

    afterEach(() => {
        mock.restore();
        for (const key of ENV_KEYS) {
            const value = savedEnv[key];
            if (value === undefined) delete process.env[key];
            else process.env[key] = value;
        }
        rmSync(root, { recursive: true, force: true });
    });

    it("lists both the temp log and the per-account fallback log", () => {
        expect(getMagicContextLogPaths("pi", { tempDir, storageDir, override: null })).toEqual([
            join(tempDir, "pi", "magic-context", "magic-context.log"),
            join(storageDir, "logs", "pi", "magic-context.log"),
            join(storageDir, "logs", "magic-context.pi.log"),
            join(storageDir, "logs", "magic-context.log"),
        ]);
    });

    it("finds logs in both places and picks the newest existing log as primary", () => {
        const piTemp = writeLog(
            join(tempDir, "pi", "magic-context", "magic-context.log"),
            "[2026-05-01T10:00:00.000Z] [magic-context][ses_a] temp pi line",
            "2026-05-01T10:00:00.000Z",
        );
        const piFallback = writeLog(
            join(storageDir, "logs", "pi", "magic-context.log"),
            "[2026-05-02T10:00:00.000Z] [magic-context][ses_a] fallback pi line",
            "2026-05-02T10:00:00.000Z",
        );
        const piFiles = inspectMagicContextLogs("pi", { tempDir, storageDir, override: null });
        expect(piFiles.filter((f) => f.exists).map((f) => f.path)).toEqual(
            expect.arrayContaining([piTemp, piFallback]),
        );

        writeLog(
            join(tempDir, "opencode2", "magic-context", "magic-context.log"),
            "[2026-03-01T00:00:00.000Z] [magic-context][ses_a] oc2 temp",
            "2026-03-01T00:00:00.000Z",
        );
        const oc1Fallback = writeLog(
            join(storageDir, "logs", "opencode", "magic-context.log"),
            "[2026-05-10T00:00:00.000Z] [magic-context][ses_a] oc1 fallback",
            "2026-05-10T00:00:00.000Z",
        );
        expect(
            collectOpenCodeIssueLogs({ tempDir, storageDir, override: null }).primaryLog.path,
        ).toBe(oc1Fallback);
        const oc2TempPath = join(tempDir, "opencode2", "magic-context", "magic-context.log");
        utimesSync(
            oc2TempPath,
            new Date("2026-06-01T00:00:00.000Z"),
            new Date("2026-06-01T00:00:00.000Z"),
        );
        expect(
            collectOpenCodeIssueLogs({ tempDir, storageDir, override: null }).primaryLog.path,
        ).toBe(oc2TempPath);
    });

    it("leaves out another account's logs and never reads or follows them", () => {
        const ownLog = writeLog(
            join(tempDir, "pi", "magic-context", "magic-context.log"),
            "[2026-05-01T10:00:00.000Z] [magic-context][ses_a] own line",
            "2026-05-01T10:00:00.000Z",
        );
        const realUid = process.getuid?.() ?? 1000;
        const places = { tempDir, storageDir, override: null };
        // Every file on disk belongs to realUid, so with a different current uid it is foreign.
        const foreign = inspectMagicContextLogs("pi", { ...places, uid: realUid + 1 });
        expect(foreign.length).toBeGreaterThan(0);
        expect(readLogLines(foreign)).toEqual([]);
        for (const uid of [realUid, null]) {
            const own = inspectMagicContextLogs("pi", { ...places, uid });
            expect(own.filter((f) => f.exists).map((f) => f.path)).toEqual([ownLog]);
        }

        if (process.platform !== "win32") {
            const link = join(tempDir, "link.log");
            symlinkSync(ownLog, link);
            expect(isOwnFile(link, realUid)).toBe(true);
            expect(isOwnFile(link, realUid + 1)).toBe(false);
            expect(isOwnFile(tempDir, realUid)).toBe(false);
        }
    });

    it("reads the log file the user chose, whoever wrote it", () => {
        const chosen = writeLog(
            join(root, "container.log"),
            "[2026-05-01T10:00:00.000Z] [magic-context][ses_a] line from a container",
            "2026-05-01T10:00:00.000Z",
        );
        const uid = (process.getuid?.() ?? 1000) + 1;
        for (const override of [chosen, ` ${chosen} `]) {
            const files = inspectMagicContextLogs("pi", { tempDir, storageDir, override, uid });
            expect(files.filter((f) => f.exists).map((f) => f.path)).toEqual([chosen]);
        }
    });

    it("finds OpenCode dumps in both places newest first", () => {
        writeDump(
            join(tempDir, "opencode", "magic-context", "historian", "ses_old", "a.xml"),
            "2026-03-01T00:00:00.000Z",
        );
        writeDump(
            join(storageDir, "logs", "opencode", "historian", "ses_new", "b.xml"),
            "2026-05-01T00:00:00.000Z",
        );
        const dumps = collectHistorianDumps([]);
        expect(dumps.sessionDumps.count).toBe(2);
        expect(dumps.sessionDumps.sessions.map((s) => s.sessionId)).toEqual(["ses_new", "ses_old"]);
    });

    it("finds Pi dumps in both places newest first and skips foreign dump files", () => {
        const tempRoot = join(tempDir, "pi", "magic-context", "historian");
        const fbRoot = join(storageDir, "logs", "pi", "historian");
        writeDump(join(tempRoot, "ses_pi_tmp", "a.xml"), "2026-03-01T00:00:00.000Z");
        writeDump(join(fbRoot, "ses_pi_fb", "b.xml"), "2026-05-01T00:00:00.000Z");
        writeDump(join(tempRoot, "flat.xml"), "2026-04-01T00:00:00.000Z");
        const dumps = collectPiHistorianDumps([]);
        expect(dumps.sessionDumps.count).toBe(2);
        expect(dumps.sessionDumps.dir).toBe(fbRoot);
        expect(dumps.sessionDumps.sessions.map((s) => s.sessionId)).toEqual([
            "ses_pi_fb",
            "ses_pi_tmp",
        ]);
        expect(dumps.legacyDumps.dir).toBe(tempRoot);
        const realUid = process.getuid?.() ?? 1000;
        expect(scanHistorianDumpFiles(tempRoot).map((f) => f.name)).toEqual(["flat.xml"]);
        expect(scanHistorianDumpFiles(tempRoot, realUid + 1)).toEqual([]);
    });
});
