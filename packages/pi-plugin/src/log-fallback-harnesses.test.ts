import { afterEach, describe, expect, mock, spyOn, test } from "bun:test";
import {
	existsSync,
	mkdirSync,
	readdirSync,
	readFileSync,
	rmSync,
	statSync,
	writeFileSync,
} from "node:fs";
import * as os from "node:os";
import { join } from "node:path";
import {
	getMagicContextHistorianDir,
	getMagicContextHistorianSessionDir,
	getMagicContextLogPath,
	getMagicContextStorageDir,
	getMagicContextTempDir,
} from "@magic-context/core/shared/data-path";
import { createTestTempDirFromPath } from "@magic-context/core/shared/test-temp-dir";

const roots: string[] = [];
const savedEnv = {
	TMPDIR: process.env.TMPDIR,
	TMP: process.env.TMP,
	TEMP: process.env.TEMP,
	XDG_DATA_HOME: process.env.XDG_DATA_HOME,
	MAGIC_CONTEXT_TEST_DATA_DIR: process.env.MAGIC_CONTEXT_TEST_DATA_DIR,
	MAGIC_CONTEXT_STORAGE_DIR: process.env.MAGIC_CONTEXT_STORAGE_DIR,
	MAGIC_CONTEXT_LOG_PATH: process.env.MAGIC_CONTEXT_LOG_PATH,
};

afterEach(() => {
	mock.restore();
	for (const [key, value] of Object.entries(savedEnv)) {
		if (value === undefined) delete process.env[key];
		else process.env[key] = value;
	}
	for (const root of roots.splice(0))
		rmSync(root, { recursive: true, force: true });
});

function fixtureRoot(prefix: string): string {
	const root = createTestTempDirFromPath(join(os.tmpdir(), prefix));
	roots.push(root);
	return root;
}

describe("Pi and Oh My Pi log and historian dump locations", () => {
	test("Pi and OMP path helpers keep usable temp paths and fall back when blocked", () => {
		const root = fixtureRoot("mc-pi-omp-paths-");
		const tempBase = join(root, "tmp");
		mkdirSync(tempBase, { recursive: true });
		process.env.TMPDIR = tempBase;
		process.env.XDG_DATA_HOME = join(root, "data");
		process.env.MAGIC_CONTEXT_TEST_DATA_DIR = join(root, "data");
		delete process.env.MAGIC_CONTEXT_STORAGE_DIR;
		delete process.env.MAGIC_CONTEXT_LOG_PATH;
		spyOn(os, "tmpdir").mockImplementation(
			() => process.env.TMPDIR ?? tempBase,
		);

		for (const harness of ["pi", "omp"] as const) {
			const defaultDir = join(tempBase, harness, "magic-context");
			expect(getMagicContextTempDir(harness)).toBe(defaultDir);
			expect(getMagicContextLogPath(harness)).toBe(
				join(defaultDir, "magic-context.log"),
			);
			expect(getMagicContextHistorianDir(harness)).toBe(
				join(defaultDir, "historian"),
			);
			expect(getMagicContextHistorianSessionDir("ses/1", harness)).toBe(
				join(defaultDir, "historian", "ses-1"),
			);
		}

		// Block temp for fresh lookups by pointing TMPDIR at a second throwaway root
		// where pi and omp are regular files.
		const secondTemp = join(root, "tmp-blocked");
		mkdirSync(secondTemp);
		writeFileSync(join(secondTemp, "pi"), "block");
		writeFileSync(join(secondTemp, "omp"), "block");
		process.env.TMPDIR = secondTemp;
		for (const harness of ["pi", "omp"] as const) {
			const fallback = join(getMagicContextStorageDir(), "logs", harness);
			expect(getMagicContextTempDir(harness)).toBe(fallback);
			expect(getMagicContextLogPath(harness)).toBe(
				join(fallback, "magic-context.log"),
			);
			expect(getMagicContextHistorianDir(harness)).toBe(
				join(fallback, "historian"),
			);
			expect(getMagicContextHistorianSessionDir("s1", harness)).toBe(
				join(fallback, "historian", "s1"),
			);
			if (process.platform !== "win32") {
				expect(statSync(fallback).mode & 0o777).toBe(0o700);
			}
		}
	});

	test("Pi and Oh My Pi write real log lines and historian dumps to the fallback when temp is unusable", async () => {
		for (const harness of ["pi", "omp"] as const) {
			const root = fixtureRoot(`mc-pi-omp-real-${harness}-`);
			const tempBase = join(root, "tmp");
			mkdirSync(tempBase, { recursive: true });
			writeFileSync(
				join(tempBase, harness),
				"another account's entry blocks us",
			);
			const dataHome = join(root, "data");

			const script = `
import fs from "node:fs";
const { setHarness } = await import(process.env.HARNESS_MODULE_URL);
setHarness(process.env.TARGET_HARNESS);
const logger = await import(process.env.LOGGER_MODULE_URL);
const paths = await import(process.env.DATA_PATH_MODULE_URL);
logger.log("host line in fallback for " + process.env.TARGET_HARNESS);
logger.flushLogger();

const storageMod = await import(process.env.STORAGE_MODULE_URL);
const runnerMod = await import(process.env.RUNNER_MODULE_URL);
const db = storageMod.openDatabase();
const executor = {
    capabilities: { tools: false, harness: process.env.TARGET_HARNESS },
    open: async () => ({ id: "child-fallback" }),
    attempt: async () => {},
    collect: async () => ({
        text: "invalid XML for " + process.env.TARGET_HARNESS,
        usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
        lengthCapped: false,
    }),
    close: async () => {},
};
const sessionId = "ses-" + process.env.TARGET_HARNESS + "-fallback";
const result = await runnerMod.runValidatedHistorianPass({
    client: undefined,
    hiddenCompletionExecutor: executor,
    db,
    parentSessionId: sessionId,
    sessionDirectory: process.env.PROJECT_DIR,
    prompt: "Messages 1-1:\\n1: U: preserve this",
    chunk: { startIndex: 1, endIndex: 1, lines: [{ ordinal: 1, messageId: "message-1" }] },
    priorCompartments: [],
    sequenceOffset: 0,
    dumpLabelBase: "fallback-probe",
});
storageMod.closeDatabase();
const logPath = paths.getMagicContextLogPath();
const logDir = paths.getMagicContextTempDir();
const sessionDumpDir = paths.getMagicContextHistorianSessionDir(sessionId);
import fs from "node:fs";
const dumpFiles = fs.readdirSync(sessionDumpDir).filter((name) => name.endsWith(".xml"));
console.log(JSON.stringify({
    ok: result.ok,
    logPath,
    logDir,
    historianDir: paths.getMagicContextHistorianDir(),
    sessionDumpDir,
    logContent: fs.readFileSync(logPath, "utf8"),
    logMode: fs.statSync(logPath).mode & 0o777,
    logDirMode: fs.statSync(logDir).mode & 0o777,
    dumpFiles,
    dumpDirMode: fs.statSync(sessionDumpDir).mode & 0o777,
    dumpModes: dumpFiles.map((name) => fs.statSync(sessionDumpDir + "/" + name).mode & 0o777),
}));
`;
			const env: Record<string, string> = {};
			for (const [key, value] of Object.entries(process.env)) {
				if (value !== undefined) env[key] = value;
			}
			env.NODE_ENV = "production";
			env.TMPDIR = tempBase;
			env.TMP = tempBase;
			env.TEMP = tempBase;
			env.XDG_DATA_HOME = dataHome;
			// Keep test storage isolation inside this throwaway root even under NODE_ENV=production.
			env.MAGIC_CONTEXT_TEST_DATA_DIR = dataHome;
			delete env.MAGIC_CONTEXT_STORAGE_DIR;
			delete env.MAGIC_CONTEXT_LOG_PATH;
			delete env.OPENCODE_DB;
			env.TARGET_HARNESS = harness;
			env.PROJECT_DIR = join(root, "project");
			mkdirSync(env.PROJECT_DIR, { recursive: true });
			env.HARNESS_MODULE_URL = new URL(
				"../../plugin/src/shared/harness.ts",
				import.meta.url,
			).href;
			env.LOGGER_MODULE_URL = new URL(
				"../../plugin/src/shared/logger.ts",
				import.meta.url,
			).href;
			env.DATA_PATH_MODULE_URL = new URL(
				"../../plugin/src/shared/data-path.ts",
				import.meta.url,
			).href;
			env.STORAGE_MODULE_URL = new URL(
				"../../plugin/src/features/magic-context/storage.ts",
				import.meta.url,
			).href;
			env.RUNNER_MODULE_URL = new URL(
				"../../plugin/src/hooks/magic-context/compartment-runner-historian.ts",
				import.meta.url,
			).href;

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
				ok: boolean;
				logPath: string;
				logDir: string;
				historianDir: string;
				sessionDumpDir: string;
				logContent: string;
				logMode: number;
				logDirMode: number;
				dumpFiles: string[];
				dumpDirMode: number;
				dumpModes: number[];
			};
			const fallbackRoot = join(
				dataHome,
				"cortexkit",
				"magic-context",
				"logs",
				harness,
			);
			expect(result.ok).toBe(false);
			expect(result.logDir).toBe(fallbackRoot);
			expect(result.logPath).toBe(join(fallbackRoot, "magic-context.log"));
			expect(result.historianDir).toBe(join(fallbackRoot, "historian"));
			expect(result.sessionDumpDir).toBe(
				join(fallbackRoot, "historian", `ses-${harness}-fallback`),
			);
			expect(result.logContent).toContain(
				`host line in fallback for ${harness}`,
			);
			expect(result.dumpFiles.length).toBeGreaterThanOrEqual(1);
			for (const file of result.dumpFiles) {
				expect(
					readFileSync(join(result.sessionDumpDir, file), "utf8"),
				).toContain(harness);
			}
			if (process.platform !== "win32") {
				expect(result.logMode).toBe(0o600);
				expect(result.logDirMode).toBe(0o700);
				expect(result.dumpDirMode).toBe(0o700);
				for (const mode of result.dumpModes) expect(mode).toBe(0o600);
			}
			expect(existsSync(join(tempBase, harness, "magic-context"))).toBe(false);
			expect(readdirSync(fallbackRoot).sort()).toEqual([
				"historian",
				"magic-context.log",
			]);
		}
	});
});
