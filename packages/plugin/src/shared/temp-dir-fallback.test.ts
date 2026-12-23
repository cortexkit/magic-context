import { afterEach, beforeEach, describe, expect, mock, spyOn, test } from "bun:test";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import {
    canUseTempDir,
    getMagicContextHistorianDir,
    getMagicContextLogPath,
    getMagicContextStorageDir,
    getMagicContextTempDir,
} from "./data-path";
import { createTestTempDirFromPath } from "./test-temp-dir";

const ENV_KEYS = [
    "TMPDIR",
    "TMP",
    "TEMP",
    "XDG_DATA_HOME",
    "MAGIC_CONTEXT_STORAGE_DIR",
    "MAGIC_CONTEXT_TEST_DATA_DIR",
    "MAGIC_CONTEXT_LOG_PATH",
] as const;

let savedEnv: Record<string, string | undefined>;
let root: string;
let tempBase: string;
const readOnlyDirs: string[] = [];

function makeReadOnly(dir: string): void {
    fs.chmodSync(dir, 0o555);
    readOnlyDirs.push(dir);
}

describe("temp log and dump folder fallback", () => {
    beforeEach(() => {
        savedEnv = Object.fromEntries(ENV_KEYS.map((key) => [key, process.env[key]]));
        root = createTestTempDirFromPath(path.join(os.tmpdir(), "mc-temp-fallback-"));
        tempBase = path.join(root, "tmp");
        fs.mkdirSync(tempBase, { recursive: true });
        for (const key of ["TMPDIR", "TMP", "TEMP"] as const) process.env[key] = tempBase;
        process.env.XDG_DATA_HOME = path.join(root, "xdg-data");
        process.env.MAGIC_CONTEXT_TEST_DATA_DIR = path.join(root, "test-data");
        delete process.env.MAGIC_CONTEXT_STORAGE_DIR;
        delete process.env.MAGIC_CONTEXT_LOG_PATH;
        spyOn(os, "tmpdir").mockImplementation(() => process.env.TMPDIR ?? tempBase);
    });

    afterEach(() => {
        for (const dir of readOnlyDirs.splice(0)) {
            try {
                fs.chmodSync(dir, 0o755);
            } catch {
                // Already gone.
            }
        }
        mock.restore();
        for (const key of ENV_KEYS) {
            const value = savedEnv[key];
            if (value === undefined) delete process.env[key];
            else process.env[key] = value;
        }
        fs.rmSync(root, { recursive: true, force: true });
    });

    test("keeps the default temp, log and historian paths when usable and honors override", () => {
        for (const harness of ["opencode", "opencode2", "pi", "omp"] as const) {
            const defaultDir = path.join(tempBase, harness, "magic-context");
            expect(getMagicContextTempDir(harness)).toBe(defaultDir);
            expect(getMagicContextLogPath(harness)).toBe(
                path.join(defaultDir, "magic-context.log"),
            );
            expect(getMagicContextHistorianDir(harness)).toBe(path.join(defaultDir, "historian"));
        }
        const override = path.join(root, "override.log");
        process.env.MAGIC_CONTEXT_LOG_PATH = override;
        expect(getMagicContextLogPath("pi")).toBe(override);
    });

    test.skipIf(process.platform === "win32")(
        "another uid's folder or symlink cannot be used, while own and no-uid checks pass",
        () => {
            const parent = path.join(tempBase, "opencode");
            fs.mkdirSync(parent, { recursive: true });
            fs.chmodSync(parent, 0o777);
            const realUid = process.getuid?.() as number;
            expect(canUseTempDir("opencode", realUid)).toBe(true);
            expect(canUseTempDir("opencode", realUid + 1)).toBe(false);
            expect(canUseTempDir("opencode", null)).toBe(true);

            // A symlink owned by someone other than `uid` is rejected; our own link passes.
            const target = path.join(root, "link-target");
            fs.mkdirSync(target);
            const piParent = path.join(tempBase, "pi");
            fs.symlinkSync(target, piParent, "dir");
            expect(canUseTempDir("pi", realUid)).toBe(true);
            expect(canUseTempDir("pi", realUid + 1)).toBe(false);
        },
    );

    test("falls back to the account's own 0700 folder when a file is in the way", () => {
        fs.writeFileSync(path.join(tempBase, "opencode"), "blocking file");
        const fallback = path.join(getMagicContextStorageDir(), "logs", "opencode");
        expect(getMagicContextTempDir("opencode")).toBe(fallback);
        if (process.platform !== "win32") {
            expect(fs.statSync(fallback).mode & 0o777).toBe(0o700);
        }
        expect(getMagicContextLogPath("opencode")).toBe(path.join(fallback, "magic-context.log"));
        expect(getMagicContextHistorianDir("opencode")).toBe(path.join(fallback, "historian"));
        expect(fs.existsSync(path.join(tempBase, "opencode", "magic-context"))).toBe(false);
    });

    test.skipIf(process.platform === "win32")(
        "falls back when the temp folder has no write permission",
        () => {
            const parent = path.join(tempBase, "pi");
            fs.mkdirSync(parent, { recursive: true });
            makeReadOnly(parent);
            const fallback = (harness: string) =>
                path.join(getMagicContextStorageDir(), "logs", harness);
            expect(getMagicContextTempDir("pi")).toBe(fallback("pi"));
            expect(fs.existsSync(path.join(parent, "magic-context"))).toBe(false);

            // Nothing has to be created here, so only a check of the folder itself shows it.
            const existing = path.join(tempBase, "omp", "magic-context");
            fs.mkdirSync(existing, { recursive: true });
            makeReadOnly(existing);
            expect(getMagicContextTempDir("omp")).toBe(fallback("omp"));
        },
    );

    test.skipIf(process.platform === "win32")(
        "uses the default folder when it is our own symlink",
        () => {
            const target = path.join(root, "own-target");
            fs.mkdirSync(target);
            fs.symlinkSync(target, path.join(tempBase, "pi"), "dir");
            const defaultDir = path.join(tempBase, "pi", "magic-context");
            expect(getMagicContextTempDir("pi")).toBe(defaultDir);
            expect(fs.existsSync(path.join(target, "magic-context"))).toBe(true);
        },
    );

    test("full disk or I/O errors do not move the folder", () => {
        const realAccess = fs.accessSync;
        for (const [harness, code] of [
            ["opencode", "ENOSPC"],
            ["pi", "EIO"],
        ] as const) {
            spyOn(fs, "accessSync").mockImplementation((target, mode) => {
                if (String(target).startsWith(tempBase)) {
                    throw Object.assign(new Error(code), { code });
                }
                return realAccess(target, mode as number);
            });
            expect(getMagicContextTempDir(harness)).toBe(
                path.join(tempBase, harness, "magic-context"),
            );
        }
    });

    test("decides once per folder, not again after the folder becomes unusable", () => {
        const defaultDir = path.join(tempBase, "opencode", "magic-context");
        expect(getMagicContextTempDir("opencode")).toBe(defaultDir);
        makeReadOnly(path.join(tempBase, "opencode"));
        for (let i = 0; i < 3; i++) {
            expect(getMagicContextTempDir("opencode")).toBe(defaultDir);
            expect(getMagicContextLogPath("opencode")).toBe(
                path.join(defaultDir, "magic-context.log"),
            );
        }
        // A different folder still decides for itself.
        expect(getMagicContextTempDir("omp")).toBe(path.join(tempBase, "omp", "magic-context"));
    });

    test.skipIf(process.platform === "win32")(
        "the real logger writes a flushed line to the fallback with mode 0600",
        async () => {
            const caseTmp = path.join(root, "logger-tmp");
            const caseXdg = path.join(root, "logger-xdg");
            fs.mkdirSync(caseTmp, { recursive: true });
            fs.writeFileSync(path.join(caseTmp, "opencode"), "blocked");

            const script = `
import fs from "node:fs";
import * as path from "node:path";
const logger = await import(process.env.LOGGER_MODULE_URL);
logger.log("first line in fallback");
logger.flushLogger();
logger.log("second line in fallback");
logger.flushLogger();
const logFile = logger.getLogFilePath();
console.log(JSON.stringify({
    logFile,
    content: fs.readFileSync(logFile, "utf8"),
    fileMode: fs.statSync(logFile).mode & 0o777,
    dirMode: fs.statSync(path.dirname(logFile)).mode & 0o777,
    swallowed: logger.getLoggerDiagnostics().swallowedWriteCount,
}));
`;
            const env: Record<string, string> = {};
            for (const [key, value] of Object.entries(process.env)) {
                if (value !== undefined) env[key] = value;
            }
            env.NODE_ENV = "production";
            env.TMPDIR = caseTmp;
            env.TMP = caseTmp;
            env.TEMP = caseTmp;
            env.XDG_DATA_HOME = caseXdg;
            env.LOGGER_MODULE_URL = new URL("./logger.ts", import.meta.url).href;
            delete env.MAGIC_CONTEXT_TEST_DATA_DIR;
            delete env.MAGIC_CONTEXT_STORAGE_DIR;
            delete env.MAGIC_CONTEXT_LOG_PATH;
            delete env.OPENCODE_DB;

            const child = Bun.spawn({
                windowsHide: true,
                cmd: [process.execPath, "--eval", script],
                cwd: import.meta.dir,
                env,
                stdout: "pipe",
                stderr: "pipe",
            });
            const [exitCode, stdout, stderr] = await Promise.all([
                child.exited,
                new Response(child.stdout).text(),
                new Response(child.stderr).text(),
            ]);
            expect(exitCode, stderr).toBe(0);
            const result = JSON.parse(stdout.trim()) as {
                logFile: string;
                content: string;
                fileMode: number;
                dirMode: number;
                swallowed: number;
            };
            expect(result.logFile).toBe(
                path.join(
                    caseXdg,
                    "cortexkit",
                    "magic-context",
                    "logs",
                    "opencode",
                    "magic-context.log",
                ),
            );
            expect(result.content).toContain("first line in fallback");
            expect(result.content).toContain("second line in fallback");
            expect(result.fileMode).toBe(0o600);
            expect(result.dirMode).toBe(0o700);
            expect(result.swallowed).toBe(0);
        },
    );
});
