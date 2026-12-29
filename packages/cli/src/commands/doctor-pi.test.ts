import { afterEach, beforeEach, describe, expect, it, setDefaultTimeout, spyOn } from "bun:test";
import {
    existsSync,
    mkdirSync,
    readFileSync,
    realpathSync,
    renameSync,
    rmSync,
    symlinkSync,
    writeFileSync,
} from "node:fs";
import * as os from "node:os";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { LATEST_SUPPORTED_VERSION } from "@magic-context/core/features/magic-context/storage-db";
import {
    __resetRpcIdentityTestHooks,
    __setRpcIdentityTestHooks,
} from "@magic-context/core/shared/rpc-utils";
import { Database } from "@magic-context/core/shared/sqlite";
import { loadPiConfig } from "@magic-context/pi-core/config";
import { parse as parseJsonc } from "comment-json";
import {
    createTestTempDirFromPath,
    getOriginalTempDirForTests,
    setProcessTempDirForTests,
} from "../../../plugin/src/shared/test-temp-dir";
import { openExistingContextDatabase } from "../lib/database-access";
import type { PiDiagnosticReport } from "../lib/diagnostics-pi";
import type { PromptIO, PromptSpinner, SelectOption } from "../lib/prompts";
import { parseDoctorArgs, type RunDoctorOptions, runDoctor } from "./doctor-pi";

setDefaultTimeout(30_000);

const tempRoots: string[] = [];
const originalHome = process.env.HOME;
const originalPiDir = process.env.PI_CODING_AGENT_DIR;
const originalDataHome = process.env.XDG_DATA_HOME;
const originalCacheHome = process.env.XDG_CACHE_HOME;
const originalConfigHome = process.env.XDG_CONFIG_HOME;
// The process temp directory outside the current test, where other tests in
// this run may have left historian dumps and logs.
let sharedTempDir = tmpdir();
let restoreTempDir: (() => void) | undefined;

function makeTempRoot(prefix = "mc-pi-doctor-"): string {
    const path = createTestTempDirFromPath(join(tmpdir(), prefix));
    tempRoots.push(path);
    return path;
}

// Doctor reads historian dumps and plugin logs under os.tmpdir(). Each test gets
// its own temp root, so files another test or an earlier run left in the shared
// temp directory cannot change what doctor reports.
beforeEach(() => {
    sharedTempDir = tmpdir();
    const testTempDir = makeTempRoot("mc-pi-doctor-tmp-");
    const restoreEnv = setProcessTempDirForTests(testTempDir);
    // Once any test in this process has assigned a new object to process.env,
    // Bun's os.tmpdir() stops seeing later TMPDIR changes, so stub it as well.
    const tmpdirStub = spyOn(os, "tmpdir").mockReturnValue(testTempDir);
    restoreTempDir = () => {
        tmpdirStub.mockRestore();
        restoreEnv();
    };
});

/**
 * Writes a historian dump for an unrelated session where the Pi plugin would
 * put it under `tempDir`, and returns a function that removes everything it
 * created, including the parent directories that did not exist before.
 */
function writeForeignHistorianDump(tempDir: string, sessionId: string): () => void {
    const segments = ["pi", "magic-context", "historian", sessionId];
    let firstCreated: string | undefined;
    let current = tempDir;
    for (const segment of segments) {
        current = join(current, segment);
        if (firstCreated === undefined && !existsSync(current)) firstCreated = current;
    }
    mkdirSync(current, { recursive: true });
    const dumpPath = join(current, "historian-initial-1.xml");
    writeFileSync(dumpPath, "<output>dump left by another test</output>\n");
    return () => {
        rmSync(firstCreated ?? dumpPath, { recursive: true, force: true });
    };
}

class MockPrompts implements PromptIO {
    readonly messages: string[] = [];
    private readonly texts: string[];
    private readonly confirms: boolean[];

    constructor(options: { texts?: string[]; confirms?: boolean[] } = {}) {
        this.texts = [...(options.texts ?? [])];
        this.confirms = [...(options.confirms ?? [])];
    }

    readonly log = {
        info: (message: string) => this.messages.push(`info:${message}`),
        success: (message: string) => this.messages.push(`success:${message}`),
        warn: (message: string) => this.messages.push(`warn:${message}`),
        error: (message: string) => this.messages.push(`error:${message}`),
        message: (message: string) => this.messages.push(`message:${message}`),
        step: (message: string) => this.messages.push(`step:${message}`),
    };

    intro(message: string): void {
        this.messages.push(`intro:${message}`);
    }

    outro(message: string): void {
        this.messages.push(`outro:${message}`);
    }

    note(message: string, title?: string): void {
        this.messages.push(`note:${title ?? ""}:${message}`);
    }

    spinner(): PromptSpinner {
        return {
            start: (message: string) => this.messages.push(`spinner-start:${message}`),
            stop: (message: string) => this.messages.push(`spinner-stop:${message}`),
        };
    }

    async confirm(): Promise<boolean> {
        return this.confirms.shift() ?? false;
    }

    async text(_message: string, options = {}): Promise<string> {
        return this.texts.shift() ?? options.initialValue ?? "mock text";
    }

    async selectOne(_message: string, options: SelectOption[]): Promise<string> {
        return options.find((option) => option.recommended)?.value ?? options[0].value;
    }
}

function setEnv(root: string, cwd: string): string {
    process.env.HOME = root;
    process.env.PI_CODING_AGENT_DIR = join(root, ".pi", "agent");
    process.env.XDG_DATA_HOME = join(root, ".local", "share");
    process.env.XDG_CACHE_HOME = join(root, ".cache");
    process.env.XDG_CONFIG_HOME = join(root, ".config");
    mkdirSync(process.env.PI_CODING_AGENT_DIR, { recursive: true });
    mkdirSync(join(process.env.XDG_CONFIG_HOME, "cortexkit"), { recursive: true });
    mkdirSync(join(cwd, ".cortexkit"), { recursive: true });
    return process.env.PI_CODING_AGENT_DIR;
}

function writeHealthyFiles(agentDir: string, cwd: string): void {
    writeFileSync(
        join(agentDir, "settings.json"),
        JSON.stringify({
            packages: ["npm:@cortexkit/pi-magic-context", "npm:other-pi-extension"],
        }),
    );
    const configHome = process.env.XDG_CONFIG_HOME ?? join(process.env.HOME ?? "", ".config");
    writeFileSync(
        join(configHome, "cortexkit", "magic-context.jsonc"),
        JSON.stringify({ embedding: { provider: "local" } }),
    );
    writeFileSync(
        join(cwd, ".cortexkit", "magic-context.jsonc"),
        JSON.stringify({ enabled: true }),
    );
}

function createInstalledPiPlugin(
    agentDir: string,
    withNativeBinding: boolean,
    withWasmFallback = false,
    withNativePackage = true,
): void {
    const pluginDir = join(agentDir, "npm", "node_modules", "@cortexkit", "pi-magic-context");
    mkdirSync(pluginDir, { recursive: true });
    writeFileSync(
        join(pluginDir, "package.json"),
        JSON.stringify({ name: "@cortexkit/pi-magic-context", version: "0.0.0" }),
    );

    if (withNativePackage) {
        const onnxDir = join(pluginDir, "node_modules", "onnxruntime-node");
        mkdirSync(onnxDir, { recursive: true });
        writeFileSync(
            join(onnxDir, "package.json"),
            JSON.stringify({ name: "onnxruntime-node", main: "index.js" }),
        );
        writeFileSync(join(onnxDir, "index.js"), "module.exports = {};\n");

        if (withNativeBinding) {
            const binDir = join(onnxDir, "bin", "napi-v6", process.platform, process.arch);
            mkdirSync(binDir, { recursive: true });
            writeFileSync(join(binDir, "onnxruntime_binding.node"), "mock native binding");
        }
    }

    if (withWasmFallback) {
        const wasmDir = join(pluginDir, "node_modules", "onnxruntime-web");
        mkdirSync(wasmDir, { recursive: true });
        writeFileSync(
            join(wasmDir, "package.json"),
            JSON.stringify({ name: "onnxruntime-web", main: "index.js" }),
        );
        writeFileSync(join(wasmDir, "index.js"), "module.exports = {};\n");
        const distDir = join(pluginDir, "dist");
        mkdirSync(distDir, { recursive: true });
        writeFileSync(join(distDir, "transformers-node-wasm.js"), "export {};\n");
    }
}

function writePiCachePackage(cacheRoot: string, version: string): string {
    const pluginDir = join(
        cacheRoot,
        "extensions",
        "npm",
        "node_modules",
        "@cortexkit",
        "pi-magic-context",
    );
    mkdirSync(pluginDir, { recursive: true });
    writeFileSync(
        join(pluginDir, "package.json"),
        JSON.stringify({ name: "@cortexkit/pi-magic-context", version }),
    );
    return pluginDir;
}

function createMockDb(): Database {
    const db = new Database(":memory:");
    db.exec(`
		CREATE TABLE tags (id INTEGER);
		CREATE TABLE compartments (id INTEGER);
		CREATE TABLE memories (id INTEGER);
		CREATE TABLE notes (id INTEGER);
		CREATE TABLE dream_runs (id INTEGER);
		INSERT INTO tags VALUES (1);
		INSERT INTO memories VALUES (1);
	`);
    return db;
}

function baseOptions(root: string, cwd: string, prompts: MockPrompts): RunDoctorOptions {
    const storageDir = join(root, ".local", "share", "cortexkit", "magic-context");
    mkdirSync(storageDir, { recursive: true });
    writeFileSync(join(storageDir, "context.db"), "mock");
    return {
        cwd,
        prompts,
        deps: {
            detectPiBinary: () => ({
                path: join(root, ".pi", "bin", "pi"),
                source: "home",
            }),
            getPiVersion: () => "0.74.0",
            listPiModels: () => [],
            getLatestNpmVersion: () => "0.1.0",
            openExistingContextDatabase: () => createMockDb(),
            now: () => new Date("2026-04-28T12:34:56Z"),
            execFileSync: () => {
                throw new Error("gh unavailable");
            },
            spawnSync: () => ({ status: 1, stdout: "", stderr: "not expected" }) as never,
            probeCacheUse: () => ({ status: "free" }),
        },
    };
}

it.each([
    "new_plugin",
    "moving",
    "none",
] as const)("Pi doctor --fix respects Setup ownership: %s", async (state) => {
    const root = makeTempRoot();
    const cwd = join(root, "project");
    const agent = setEnv(root, cwd);
    const settings = join(agent, "settings.json");
    const before = '{"packages":["npm:other-pi-extension"]}\n';
    writeFileSync(settings, before);
    const records = join(root, ".local", "share", "cortexkit", "setup", "own-apps");
    mkdirSync(records, { recursive: true });
    if (state !== "none") {
        const now = Date.now();
        writeFileSync(
            join(records, "pi.json"),
            JSON.stringify({
                schema: "ck.own-app/v1",
                app: "pi",
                state,
                parts: ["magic-context"],
                config_dirs: [agent],
                since_ms: now,
                ...(state === "moving" && { until_ms: now + 60_000 }),
            }),
        );
    }
    const prompts = new MockPrompts();
    await runDoctor({ ...baseOptions(root, cwd, prompts), fix: true });
    if (state === "none") {
        expect(readFileSync(settings, "utf8")).toContain("npm:@cortexkit/pi-magic-context");
        expect(prompts.messages.join("\n")).toContain("Magic Context is not installed there");
    } else {
        expect(readFileSync(settings, "utf8")).toBe(before);
        expect(prompts.messages.filter((line) => line.includes("CortexKit Setup state:"))).toEqual([
            `info:Pi CortexKit Setup state: ${state}`,
        ]);
        expect(prompts.messages.join("\n")).not.toContain("Magic Context is not installed there");
    }
});

// Setup may have moved a Pi that never had a settings file. The repair must not
// create one just to register this plugin again.
it("Pi doctor --fix creates no settings file for a Pi that CortexKit Setup owns", async () => {
    const root = makeTempRoot();
    const cwd = join(root, "project");
    const agent = setEnv(root, cwd);
    const settings = join(agent, "settings.json");
    rmSync(settings, { force: true });
    const records = join(root, ".local", "share", "cortexkit", "setup", "own-apps");
    mkdirSync(records, { recursive: true });
    writeFileSync(
        join(records, "pi.json"),
        JSON.stringify({
            schema: "ck.own-app/v1",
            app: "pi",
            state: "new_plugin",
            parts: ["magic-context"],
            config_dirs: [agent],
            since_ms: Date.now(),
        }),
    );
    const prompts = new MockPrompts();
    await runDoctor({ ...baseOptions(root, cwd, prompts), fix: true });
    expect(existsSync(settings)).toBe(false);
});

afterEach(() => {
    restoreTempDir?.();
    restoreTempDir = undefined;
    if (originalHome === undefined) delete process.env.HOME;
    else process.env.HOME = originalHome;
    if (originalPiDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
    else process.env.PI_CODING_AGENT_DIR = originalPiDir;
    if (originalDataHome === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = originalDataHome;
    if (originalCacheHome === undefined) delete process.env.XDG_CACHE_HOME;
    else process.env.XDG_CACHE_HOME = originalCacheHome;
    if (originalConfigHome === undefined) delete process.env.XDG_CONFIG_HOME;
    else process.env.XDG_CONFIG_HOME = originalConfigHome;

    for (const path of tempRoots.splice(0)) {
        rmSync(path, { recursive: true, force: true });
    }
});

describe("Pi doctor", () => {
    it("checks the exact tokenizer for each real Pi extension entry even with embeddings off", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        writeFileSync(
            join(root, ".config", "cortexkit", "magic-context.jsonc"),
            JSON.stringify({ embedding: { provider: "off" } }),
        );
        const installed = join(agentDir, "npm", "node_modules", "@cortexkit", "pi-magic-context");
        const linked = makeTempRoot("mc-pi-doctor-linked-entry-");
        mkdirSync(installed, { recursive: true });
        writeFileSync(
            join(installed, "package.json"),
            JSON.stringify({
                name: "@cortexkit/pi-magic-context",
                pi: { extensions: ["./linked/entry.mjs", "./healthy.mjs"] },
            }),
        );
        const missingEntry = join(linked, "entry.mjs");
        writeFileSync(missingEntry, "export {};");
        symlinkSync(linked, join(installed, "linked"), "junction");
        writeFileSync(join(installed, "healthy.mjs"), "export {};");
        const tokenizer = join(installed, "node_modules", "ai-tokenizer");
        mkdirSync(tokenizer, { recursive: true });
        writeFileSync(
            join(tokenizer, "package.json"),
            JSON.stringify({
                exports: { ".": "./index.cjs", "./encoding/claude": "./claude.cjs" },
            }),
        );
        writeFileSync(join(tokenizer, "index.cjs"), "throw new Error('do not load the package');");
        writeFileSync(
            join(tokenizer, "claude.cjs"),
            "throw new Error('do not load the encoding');",
        );

        const prompts = new MockPrompts();
        expect(await runDoctor(baseOptions(root, cwd, prompts))).toBe(0);
        const findings = prompts.messages.filter((line) => line.includes("Exact tokenizer"));
        expect(findings).toHaveLength(1);
        expect(findings[0]).toContain(
            `warn:WARN Exact tokenizer is not reachable from ${realpathSync(missingEntry)}`,
        );
        expect(findings[0]).toContain("Token counts are approximate");
        expect(findings[0]).toContain(
            `Install the plugin's dependencies in ${realpathSync(linked)}`,
        );
    });

    it("warns about an old store that has not reached the shared location", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        writeHealthyFiles(setEnv(root, cwd), cwd);
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        const dataDir = join(root, ".local", "share");
        rmSync(join(dataDir, "cortexkit", "magic-context", "context.db"));
        const oldDir = join(dataDir, "opencode", "storage", "plugin", "magic-context");
        mkdirSync(oldDir, { recursive: true });
        writeFileSync(join(oldDir, "context.db"), "old data");
        await runDoctor(options);
        const warnings = prompts.messages.filter((line) => line.includes("The next start"));
        expect(warnings).toHaveLength(1);
        expect(warnings[0]).toStartWith("warn:WARN ");
        expect(warnings[0]).toContain(join(oldDir, "context.db"));
        expect(prompts.messages.join("\n")).not.toContain("runtime will create it");
    });

    it("parses v22 backfill flags", () => {
        expect(
            parseDoctorArgs([
                "--check-v22-backfill",
                "--retry-v22-backfill",
                "--rekey-v22-dir-identity",
                "/tmp/project",
            ]),
        ).toMatchObject({
            checkV22Backfill: true,
            retryV22Backfill: true,
            rekeyV22DirIdentity: "/tmp/project",
        });
    });

    it("parses --report as a non-interactive issue flow", () => {
        expect(parseDoctorArgs(["--report", "diagnostics.md"])).toMatchObject({
            issue: true,
            report: "diagnostics.md",
        });
    });

    it("fails the runtime JSONC parse check for a recoverable leading backslash", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const configHome = process.env.XDG_CONFIG_HOME ?? join(root, ".config");
        writeFileSync(
            join(configHome, "cortexkit", "magic-context.jsonc"),
            '\\{\n  "cache_ttl": "1h"\n}',
        );
        const prompts = new MockPrompts();

        const code = await runDoctor(baseOptions(root, cwd, prompts));

        expect(code).toBe(1);
        const output = prompts.messages.join("\n");
        expect(output).toContain("FAIL user magic-context.jsonc is invalid JSONC");
        expect(output).toContain(":1:1: invalid symbol");
        expect(output).not.toContain("PASS user magic-context.jsonc is valid JSONC");
    });

    it("passes Phase 1 with a healthy mocked environment", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const prompts = new MockPrompts();

        const code = await runDoctor(baseOptions(root, cwd, prompts));

        expect(code).toBe(0);
        const output = prompts.messages.join("\n");
        expect(output).toContain("PASS Pi 0.74.0 detected");
        expect(output).toContain("PASS npm:@cortexkit/pi-magic-context is registered");
        expect(output).toContain("PASS SQLite integrity_check: ok");
        expect(output).toContain(
            `WARN Magic Context storage is at ${join(root, ".local", "share", "cortexkit", "magic-context")}, outside the folder Engram backs up (~/.local/share/cortexkit/magic-context). It is not included in CortexKit backups.`,
        );
        expect(output).toContain("Summary: PASS");
        expect(output).toContain("FAIL 0");
    });

    it("reports a shared store that holds no tables as new while a Pi process is live", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        // A store that holds no tables, as a first start leaves it before it
        // creates any.
        options.deps.openExistingContextDatabase = () => new Database(":memory:");
        __setRpcIdentityTestHooks({
            processListExecFileSync: (() =>
                " 41001 node /opt/node_modules/@mariozechner/pi-coding-agent/dist/cli.js\n") as never,
        });
        try {
            await runDoctor(options);

            const output = prompts.messages.join("\n");
            expect(output).toContain(
                `New store: context.db holds no tables yet; this build creates it at v${LATEST_SUPPORTED_VERSION} on first start.`,
            );
            expect(output).not.toContain("cannot migrate the shared database");
            expect(output).not.toContain("PID 41001");
        } finally {
            __resetRpcIdentityTestHooks();
        }
    });

    it("reports a blocked upgrade for a used shared store at upstream version 0 while a Pi process is live", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const prompts = new MockPrompts();
        // The mocked store holds tables but no schema_migrations table, so it
        // reads as upstream version 0 although it has been used.
        const options = baseOptions(root, cwd, prompts);
        __setRpcIdentityTestHooks({
            processListExecFileSync: (() =>
                " 41001 node /opt/node_modules/@mariozechner/pi-coding-agent/dist/cli.js\n") as never,
        });
        try {
            const code = await runDoctor(options);

            const output = prompts.messages.join("\n");
            expect(output).toContain("cannot migrate the shared database");
            expect(output).toContain("Pi (PID 41001)");
            expect(output).toContain(
                `The database is at upstream migration v0; this build needs v${LATEST_SUPPORTED_VERSION}.`,
            );
            expect(output).not.toContain("New store:");
            expect(code).not.toBe(0);
        } finally {
            __resetRpcIdentityTestHooks();
        }
    });

    it("does not fail or run Pi checks when Magic Context is not installed", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        writeFileSync(
            join(agentDir, "settings.json"),
            JSON.stringify({ packages: ["npm:other-pi-extension"] }),
        );
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        if (!options.deps) throw new Error("expected doctor dependencies");
        options.deps.getPiVersion = () => "0.70.0";

        const code = await runDoctor(options);

        expect(code).toBe(0);
        expect(prompts.messages).toContain(
            "info:INFO Pi 0.70.0 found; Magic Context is not installed there (run setup to add it)",
        );
        expect(
            prompts.messages.filter((message) => message.startsWith("info:INFO Pi ")),
        ).toHaveLength(1);
        expect(prompts.messages.filter((message) => message.startsWith("error:"))).toHaveLength(0);
        expect(prompts.messages.join("\n")).toContain("FAIL 0");
        expect(prompts.messages.join("\n")).not.toContain("older than required 0.74.0");
    });

    it("still fails when Magic Context is installed on an old Pi version", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        if (!options.deps) throw new Error("expected doctor dependencies");
        options.deps.getPiVersion = () => "0.70.0";

        const code = await runDoctor(options);

        expect(code).toBe(1);
        expect(prompts.messages.join("\n")).toContain("Pi 0.70.0 is older than required 0.74.0");
    });

    it("reports the retired mural.model as one config warning", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const configHome = process.env.XDG_CONFIG_HOME ?? join(root, ".config");
        writeFileSync(
            join(configHome, "cortexkit", "magic-context.jsonc"),
            JSON.stringify({
                embedding: { provider: "local" },
                mural: { enabled: true, model: "google/antigravity-gemini-3.8-flash" },
            }),
        );
        const prompts = new MockPrompts();

        await runDoctor(baseOptions(root, cwd, prompts));

        const output = prompts.messages.join("\n");
        const muralWarnings = output
            .split("\n")
            .filter((line) => line.includes("mural.model is deprecated and ignored"));
        expect(muralWarnings).toHaveLength(1);
        expect(muralWarnings[0]).toContain("WARN");
        expect(muralWarnings[0]).toContain(
            "compress-cues now uses the dreamer model for each harness",
        );
        expect(output).not.toContain("PASS Pi Magic Context config loads successfully");
    });

    it.each([
        "literal",
        "expanded",
    ] as const)("prints the Pi loader's %s unknown nightly task warning once in doctor", async (kind) => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const path = join(root, ".config", "cortexkit", "magic-context.jsonc");
        const secret = "sk-fixture-nightly-task-do-not-print";
        const task = kind === "literal" ? "refresh-prmiers" : "{env:TEST_NIGHTLY_TASK}";
        const warningText =
            kind === "literal"
                ? '"dreamer.tasks.refresh-prmiers": unknown task name, ignoring.'
                : "a nightly task name from variable expansion is unknown, ignoring.";
        writeFileSync(
            path,
            JSON.stringify({
                embedding: { provider: "local" },
                dreamer: {
                    tasks: {
                        [task]: { schedule: "" },
                        "refresh-primers": { schedule: "15 2 * * *" },
                    },
                },
            }),
        );
        const prompts = new MockPrompts();

        const previousSecret = process.env.TEST_NIGHTLY_TASK;
        process.env.TEST_NIGHTLY_TASK = secret;
        try {
            await runDoctor(baseOptions(root, cwd, prompts));
            const lines = prompts.messages.filter((line) => line.includes(warningText));
            expect(prompts.messages.join("\n")).not.toContain(secret);
            expect(lines).toHaveLength(1);
            const warning = loadPiConfig({ cwd }).warnings.find((entry) =>
                entry.includes(warningText),
            );
            expect(warning).toContain(`${path}: ${warningText}`);
            expect(lines[0]).toContain(`WARN ${warning}`);
        } finally {
            if (previousSecret === undefined) delete process.env.TEST_NIGHTLY_TASK;
            else process.env.TEST_NIGHTLY_TASK = previousSecret;
        }
    });

    it("names the database and repair command when integrity_check fails", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        const damaged = createMockDb();
        const originalPrepare = damaged.prepare.bind(damaged);
        (damaged as Database & { prepare: typeof damaged.prepare }).prepare = ((sql: string) => {
            if (sql === "PRAGMA integrity_check") {
                return { get: () => ({ integrity_check: "invalid page number 42" }) };
            }
            return originalPrepare(sql);
        }) as typeof damaged.prepare;
        if (!options.deps) throw new Error("expected doctor dependencies");
        options.deps.openExistingContextDatabase = () => damaged;
        const code = await runDoctor(options);
        expect(code).toBe(1);

        const output = prompts.messages.join("\n");
        const dbPath = join(root, ".local", "share", "cortexkit", "magic-context", "context.db");
        expect(output).toContain(`Database: ${dbPath}`);
        expect(output).toContain("bunx @cortexkit/magic-context@latest doctor repair-db");
    });

    it("leaves an older supported shared DB schema unchanged", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        const dbPath = join(root, ".local", "share", "cortexkit", "magic-context", "context.db");
        rmSync(dbPath);
        const fixture = new Database(dbPath);
        fixture.exec(`
            CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY);
            INSERT INTO schema_migrations(version) VALUES (50);
            CREATE TABLE tags (id INTEGER);
            CREATE TABLE compartments (id INTEGER);
            CREATE TABLE memories (id INTEGER);
            CREATE TABLE notes (id INTEGER);
            CREATE TABLE dream_runs (id INTEGER);
        `);
        fixture.close();
        if (!options.deps) throw new Error("expected doctor dependencies");
        options.deps.openExistingContextDatabase = openExistingContextDatabase;

        const code = await runDoctor(options);

        expect(code).toBe(0);
        const reopened = new Database(dbPath);
        const version = reopened
            .prepare("SELECT MAX(version) AS version FROM schema_migrations")
            .get() as {
            version: number;
        };
        reopened.close();
        expect(version.version).toBe(50);
        expect(prompts.messages.join("\n")).toContain(
            "PASS Opened the shared DB read-only with a supported schema",
        );
        // The stable storage-version probe reports the live DB schema (50) against
        // this binary's fence, matching the values the RPC status surface carries.
        const output = prompts.messages.join("\n");
        expect(output).toContain("context_db_schema_version=50");
        expect(output).toContain(`plugin_supported_version=${LATEST_SUPPORTED_VERSION}`);
    });

    it("warns when the local onnxruntime native binding is absent", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        createInstalledPiPlugin(agentDir, false);
        const prompts = new MockPrompts();

        const code = await runDoctor(baseOptions(root, cwd, prompts));

        expect(code).toBe(0);
        const output = prompts.messages.join("\n");
        expect(output).toContain(
            "WARN Embedding provider: local — native runtime and WASM fallback both unavailable",
        );
        expect(output).toContain("postinstall likely failed");
        expect(output).toContain("Stale Pi extension cache found");
        expect(output).toContain("WARN 3");
    });

    it("does not count historian dumps left in the shared or the machine's temp directory", async () => {
        // Tests that make the historian dump a response write under os.tmpdir(),
        // and the machine's temp directory can hold dumps from earlier runs.
        // Doctor must report neither in this test's otherwise clean setup.
        const sessionId = `pi-doctor-foreign-${process.pid}-${Date.now()}`;
        const tempDirs = [...new Set([sharedTempDir, getOriginalTempDirForTests()])];
        const removers: Array<() => void> = [];
        try {
            for (const tempDir of tempDirs) {
                removers.push(writeForeignHistorianDump(tempDir, sessionId));
            }
            const root = makeTempRoot();
            const cwd = makeTempRoot("mc-pi-doctor-cwd-");
            const agentDir = setEnv(root, cwd);
            writeHealthyFiles(agentDir, cwd);
            createInstalledPiPlugin(agentDir, false);
            const prompts = new MockPrompts();

            const code = await runDoctor(baseOptions(root, cwd, prompts));

            expect(code).toBe(0);
            const output = prompts.messages.join("\n");
            expect(output).not.toContain("Historian debug dumps");
            expect(output).not.toContain(sessionId);
            expect(output).toContain("WARN 3");
        } finally {
            for (const remove of removers) remove();
        }
    });

    it("skips unrelated local dev-path packages and broken trees when probing the embedding runtime", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);

        // Unrelated local extension: has a package.json but is NOT the
        // magic-context plugin. Must not be probed as an embedding candidate.
        const unrelatedPlugin = makeTempRoot("mc-pi-doctor-unrelated-");
        writeFileSync(
            join(unrelatedPlugin, "package.json"),
            JSON.stringify({ name: "pi-tree-git-checkpoint", version: "0.0.0" }),
        );
        // Local dev tree of the actual plugin that is missing all embedding deps.
        const brokenDevTree = makeTempRoot("mc-pi-doctor-dev-");
        writeFileSync(
            join(brokenDevTree, "package.json"),
            JSON.stringify({ name: "@cortexkit/pi-magic-context", version: "0.0.0-dev" }),
        );

        writeFileSync(
            join(agentDir, "settings.json"),
            JSON.stringify({
                packages: ["npm:@cortexkit/pi-magic-context", unrelatedPlugin, brokenDevTree],
            }),
        );
        createInstalledPiPlugin(agentDir, true);
        const prompts = new MockPrompts();

        const code = await runDoctor(baseOptions(root, cwd, prompts));

        expect(code).toBe(1);
        const output = prompts.messages.join("\n");
        expect(output).toContain("Multiple magic-context entries in Pi packages[]");
        expect(output).toContain("PASS Embedding provider: local (native runtime selected and OK)");
        expect(output).not.toContain(
            "WARN Embedding provider: local — native runtime and WASM fallback both unavailable",
        );
    });

    it("prefers a later native-capable install over an earlier WASM fallback", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);

        // Local dev tree of the actual plugin with only a WASM fallback
        // (no native binding) — probing it alone would report a degraded
        // runtime.
        const wasmDevTree = makeTempRoot("mc-pi-doctor-wasm-dev-");
        mkdirSync(join(wasmDevTree, "node_modules", "onnxruntime-web"), {
            recursive: true,
        });
        writeFileSync(
            join(wasmDevTree, "node_modules", "onnxruntime-web", "package.json"),
            JSON.stringify({ name: "onnxruntime-web", main: "index.js" }),
        );
        writeFileSync(
            join(wasmDevTree, "node_modules", "onnxruntime-web", "index.js"),
            "module.exports = {};\n",
        );
        mkdirSync(join(wasmDevTree, "dist"), { recursive: true });
        writeFileSync(join(wasmDevTree, "dist", "transformers-node-wasm.js"), "export {};\n");
        writeFileSync(
            join(wasmDevTree, "package.json"),
            JSON.stringify({ name: "@cortexkit/pi-magic-context", version: "0.0.0-dev" }),
        );

        writeFileSync(
            join(agentDir, "settings.json"),
            JSON.stringify({
                packages: ["npm:@cortexkit/pi-magic-context", wasmDevTree],
            }),
        );
        createInstalledPiPlugin(agentDir, true);
        const prompts = new MockPrompts();

        const code = await runDoctor(baseOptions(root, cwd, prompts));

        expect(code).toBe(1);
        const output = prompts.messages.join("\n");
        expect(output).toContain("Multiple magic-context entries in Pi packages[]");
        expect(output).toContain("PASS Embedding provider: local (native runtime selected and OK)");
        expect(output).not.toContain(
            "WARN Embedding provider: local — onnxruntime-node native binding failed",
        );
    });

    it("reports unverified, not a broken-runtime WARN, when only unrelated local packages are registered", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);

        // Only an unrelated local extension is registered; the magic-context
        // managed install tree is absent. The unrelated package must not be
        // probed as an embedding candidate, so doctor reports unverified
        // instead of blaming it for a missing onnxruntime.
        const unrelatedPlugin = makeTempRoot("mc-pi-doctor-unrelated-");
        writeFileSync(
            join(unrelatedPlugin, "package.json"),
            JSON.stringify({ name: "pi-tree-git-checkpoint", version: "0.0.0" }),
        );
        writeFileSync(
            join(agentDir, "settings.json"),
            JSON.stringify({
                packages: ["npm:@cortexkit/pi-magic-context", unrelatedPlugin],
            }),
        );
        const prompts = new MockPrompts();

        const code = await runDoctor(baseOptions(root, cwd, prompts));

        expect(code).toBe(0);
        const output = prompts.messages.join("\n");
        expect(output).toContain(
            "selected runtime unverified (no installed plugin tree found to inspect)",
        );
        expect(output).not.toContain(
            "WARN Embedding provider: local — native runtime and WASM fallback both unavailable",
        );
    });

    it("reports every broken candidate with its native and WASM reasons", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const brokenTrees = [makeTempRoot("mc-broken-first-"), makeTempRoot("mc-broken-second-")];
        for (const tree of brokenTrees) {
            writeFileSync(
                join(tree, "package.json"),
                JSON.stringify({ name: "@cortexkit/pi-magic-context" }),
            );
        }
        writeFileSync(
            join(agentDir, "settings.json"),
            JSON.stringify({ packages: ["npm:@cortexkit/pi-magic-context", ...brokenTrees] }),
        );
        const prompts = new MockPrompts();
        await runDoctor(baseOptions(root, cwd, prompts));
        const warnings = prompts.messages.filter((message) =>
            message.includes("WARN Embedding provider: local"),
        );
        for (const tree of brokenTrees) {
            expect(
                warnings.some(
                    (warning) =>
                        warning.includes(tree) &&
                        warning.includes("native:") &&
                        warning.includes("WASM:"),
                ),
            ).toBe(true);
        }
    });

    it.each([
        false,
        true,
    ])("detects npm plus local Magic Context identity (object source: %s)", async (objectSource) => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const localDir = join(agentDir, "local-plugin");
        mkdirSync(localDir);
        writeFileSync(
            join(localDir, "package.json"),
            JSON.stringify({ name: "@cortexkit/pi-magic-context" }),
        );
        const source = "./local-plugin";
        writeFileSync(
            join(agentDir, "settings.json"),
            JSON.stringify({
                packages: ["npm:@cortexkit/pi-magic-context", objectSource ? { source } : source],
            }),
        );
        const prompts = new MockPrompts();
        expect(await runDoctor(baseOptions(root, cwd, prompts))).toBe(1);
        const output = prompts.messages.join("\n");
        expect(output).toContain("Multiple magic-context entries in Pi packages[]");
        expect(output).toContain(source);
        expect(output).not.toContain("Other Pi extensions registered:");
        expect(output).not.toContain("selected runtime unverified");
    });

    it("reports the WASM fallback when onnxruntime-node is completely absent", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        createInstalledPiPlugin(agentDir, false, true, false);
        const prompts = new MockPrompts();

        const code = await runDoctor(baseOptions(root, cwd, prompts));

        expect(code).toBe(0);
        const output = prompts.messages.join("\n");
        expect(output).toContain(
            "WARN Embedding provider: local — onnxruntime-node native binding failed",
        );
        expect(output).toContain("WASM fallback active");
        expect(output).not.toContain("native runtime and WASM fallback both unavailable");
    });

    it("passes the local embedding check when the onnxruntime native binding is present", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        createInstalledPiPlugin(agentDir, true);
        const prompts = new MockPrompts();

        const code = await runDoctor(baseOptions(root, cwd, prompts));

        expect(code).toBe(0);
        const output = prompts.messages.join("\n");
        expect(output).toContain("PASS Embedding provider: local (native runtime selected and OK)");
    });

    it("repairs missing package entry and missing user config in --force mode", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeFileSync(join(agentDir, "settings.json"), JSON.stringify({ packages: [] }));
        writeFileSync(
            join(cwd, ".cortexkit", "magic-context.jsonc"),
            JSON.stringify({ enabled: true }),
        );
        const prompts = new MockPrompts();

        const code = await runDoctor({
            ...baseOptions(root, cwd, prompts),
            force: true,
        });

        expect(code).toBe(0);
        const settings = parseJsonc(readFileSync(join(agentDir, "settings.json"), "utf-8")) as {
            packages?: string[];
        };
        expect(settings.packages).toContain("npm:@cortexkit/pi-magic-context");
        // Only $schema is written: explicit copies of every schema default would
        // pin them, so later default changes would never reach this user.
        expect(
            parseJsonc(
                readFileSync(join(root, ".config", "cortexkit", "magic-context.jsonc"), "utf-8"),
            ),
        ).toEqual({
            $schema:
                "https://raw.githubusercontent.com/cortexkit/magic-context/master/assets/magic-context.schema.json",
        });
        const output = prompts.messages.join("\n");
        expect(output).toContain(
            "INFO Pi 0.74.0 found; Magic Context is not installed there (run setup to add it)",
        );
        expect(output).not.toContain(
            "FAIL npm:@cortexkit/pi-magic-context is missing from packages[]",
        );
        expect(output).toContain("Added npm:@cortexkit/pi-magic-context");
        expect(output).toContain("Wrote default Magic Context config");
        expect(output).toContain("Repair attempted; 2 item(s) changed");
    });

    it("migrates legacy Pi user config before --force writes a default", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        const settingsPath = join(agentDir, "settings.json");
        const legacyPath = join(agentDir, "magic-context.jsonc");
        writeFileSync(settingsPath, JSON.stringify({ packages: [] }));
        writeFileSync(legacyPath, JSON.stringify({ protected_tokens: 13 }));
        writeFileSync(
            join(cwd, ".cortexkit", "magic-context.jsonc"),
            JSON.stringify({ enabled: true }),
        );
        const prompts = new MockPrompts();

        const code = await runDoctor({
            ...baseOptions(root, cwd, prompts),
            force: true,
        });

        expect(code).toBe(0);
        const targetPath = join(root, ".config", "cortexkit", "magic-context.jsonc");
        const config = parseJsonc(readFileSync(targetPath, "utf-8")) as {
            protected_tokens?: number;
        };
        expect(config.protected_tokens).toBe(13);
        expect(existsSync(legacyPath)).toBe(false);
        expect(existsSync(`${legacyPath}.MOVED_READPLEASE`)).toBe(true);
        const output = prompts.messages.join("\n");
        expect(output).toContain(
            "INFO Pi 0.74.0 found; Magic Context is not installed there (run setup to add it)",
        );
        expect(output).not.toContain(
            "FAIL npm:@cortexkit/pi-magic-context is missing from packages[]",
        );
        expect(output).toContain("Migrated Magic Context user config");
        expect(output).not.toContain("Wrote default Magic Context config");
    });

    it("does not write a default when legacy user configs conflict", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeFileSync(
            join(agentDir, "settings.json"),
            JSON.stringify({ packages: ["npm:@cortexkit/pi-magic-context"] }),
        );
        writeFileSync(
            join(cwd, ".cortexkit", "magic-context.jsonc"),
            JSON.stringify({ enabled: true }),
        );
        const opencodeDir = join(root, ".config", "opencode");
        mkdirSync(opencodeDir, { recursive: true });
        writeFileSync(
            join(opencodeDir, "magic-context.jsonc"),
            JSON.stringify({ protected_tokens: 7 }),
        );
        writeFileSync(
            join(agentDir, "magic-context.jsonc"),
            JSON.stringify({ protected_tokens: 13 }),
        );
        const prompts = new MockPrompts();

        const code = await runDoctor({
            ...baseOptions(root, cwd, prompts),
            force: true,
        });

        expect(code).toBe(0);
        expect(existsSync(join(root, ".config", "cortexkit", "magic-context.jsonc"))).toBe(false);
        const output = prompts.messages.join("\n");
        expect(output).toContain("Magic Context user config migration refused");
        expect(output).toContain("Default config repair skipped");
        expect(output).not.toContain("Wrote default Magic Context config");
    });

    it("recognizes object-form Magic Context package and preserves object entries during repair", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        const settingsPath = join(agentDir, "settings.json");
        writeFileSync(
            settingsPath,
            JSON.stringify({
                packages: [
                    { name: "npm:@cortexkit/pi-magic-context", version: "1.2.3" },
                    { name: "third-party-extension", version: "9.9.9", enabled: true },
                    "npm:other-pi-extension",
                ],
            }),
        );
        writeFileSync(
            join(root, ".config", "cortexkit", "magic-context.jsonc"),
            JSON.stringify({ embedding: { provider: "local" } }),
        );
        writeFileSync(
            join(cwd, ".cortexkit", "magic-context.jsonc"),
            JSON.stringify({ enabled: true }),
        );
        const prompts = new MockPrompts();

        const code = await runDoctor({
            ...baseOptions(root, cwd, prompts),
            force: true,
        });

        expect(code).toBe(0);
        const settings = parseJsonc(readFileSync(settingsPath, "utf-8")) as {
            packages?: unknown[];
        };
        expect(settings.packages).toEqual([
            { name: "npm:@cortexkit/pi-magic-context", version: "1.2.3" },
            { name: "third-party-extension", version: "9.9.9", enabled: true },
            "npm:other-pi-extension",
        ]);
        const output = prompts.messages.join("\n");
        expect(output).toContain("PASS npm:@cortexkit/pi-magic-context is registered");
        expect(output).not.toContain("Added npm:@cortexkit/pi-magic-context");
    });

    it("generates a sanitized markdown report in --issue mode without calling gh create", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        writeFileSync(
            join(tmpdir(), "magic-context.log"),
            `token=abc123\nUser path ${root}/secret with sk-12345678901234567890\n`,
        );
        let ghCreateCalled = false;
        const logged: unknown[] = [];
        const originalConsoleLog = console.log;
        console.log = (...args: unknown[]) => {
            logged.push(...args);
        };
        const prompts = new MockPrompts({
            texts: ["Bug title", "Failure after running the command"],
        });
        const diagnosticReport: PiDiagnosticReport = {
            timestamp: "2026-04-28T12:34:56.000Z",
            platform: "darwin",
            arch: "arm64",
            nodeVersion: "v24.0.0",
            pluginVersion: "0.1.0",
            piInstalled: true,
            piPath: join(root, ".pi", "bin", "pi"),
            piVersion: "0.74.0",
            settings: {
                path: join(agentDir, "settings.json"),
                exists: true,
                hasMagicContextPackage: true,
                packages: ["npm:@cortexkit/pi-magic-context"],
            },
            configPaths: {
                agentDir,
                userConfig: join(root, ".config", "cortexkit", "magic-context.jsonc"),
                projectConfig: join(cwd, ".cortexkit", "magic-context.jsonc"),
            },
            userConfig: {
                path: join(root, ".config", "cortexkit", "magic-context.jsonc"),
                exists: true,
                flags: { embedding: { provider: "local" } },
            },
            projectConfig: {
                path: join(cwd, ".cortexkit", "magic-context.jsonc"),
                exists: true,
                flags: { enabled: true },
            },
            loadedConfigPaths: ["<HOME>/.config/cortexkit/magic-context.jsonc"],
            loadWarnings: [],
            storageDir: {
                path: join(root, ".local", "share", "cortexkit", "magic-context"),
                exists: true,
                contextDbSizeBytes: 4,
            },
            conflicts: { knownConflicts: [], otherPiExtensions: [] },
            logFile: {
                path: join(tmpdir(), "magic-context.log"),
                exists: true,
                sizeKb: 1,
            },
            recentSessions: [],
            historianDumps: {
                sessionDumps: {
                    dir: join(tmpdir(), "pi", "magic-context", "historian"),
                    count: 0,
                    sessionCount: 0,
                    sessions: [],
                },
                byProject: [],
                legacyDumps: {
                    dir: join(tmpdir(), "pi", "magic-context", "historian"),
                    count: 0,
                    recent: [],
                },
            },
        };

        const options = baseOptions(root, cwd, prompts);
        try {
            const code = await runDoctor({
                ...options,
                issue: true,
                deps: {
                    ...options.deps,
                    collectDiagnostics: async () => diagnosticReport,
                    execFileSync: () => {
                        throw new Error("gh unavailable");
                    },
                    spawnSync: () => {
                        ghCreateCalled = true;
                        return { status: 0, stdout: "", stderr: "" } as never;
                    },
                },
            });

            expect(code).toBe(0);
        } finally {
            console.log = originalConsoleLog;
        }

        expect(ghCreateCalled).toBe(false);
        expect(logged.join("\n")).toContain("[pi] Bug title");
        expect(logged.join("\n")).toContain("Failure after running the command");
        const reportPath = join(cwd, "magic-context-pi-issue-20260428-123456.md");
        expect(existsSync(reportPath)).toBe(true);
        const report = readFileSync(reportPath, "utf-8");
        expect(report).toContain("[pi] Bug title");
        expect(report).toContain("Failure after running the command");
        expect(report).toContain("~/path-");
        expect(report).not.toContain(root);
        expect(report).not.toContain("abc123");
        expect(report).not.toContain("sk-12345678901234567890");

        const nonInteractivePrompts = new MockPrompts();
        const explicitReportPath = join(cwd, "explicit-report.md");
        const nonInteractiveCode = await runDoctor({
            ...options,
            issue: true,
            report: explicitReportPath,
            prompts: nonInteractivePrompts,
            deps: {
                ...options.deps,
                collectDiagnostics: async () => diagnosticReport,
            },
        });
        expect(nonInteractiveCode).toBe(0);
        expect(existsSync(explicitReportPath)).toBe(true);
        expect(nonInteractivePrompts.messages.some((message) => message.startsWith("intro:"))).toBe(
            false,
        );
        expect(
            nonInteractivePrompts.messages.some((message) => message.startsWith("spinner-start:")),
        ).toBe(false);
    });

    it("clears only stale Pi caches with --fix and also clears current caches with --force", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const stale = writePiCachePackage(join(root, ".pi", "cache"), "0.0.9");
        const current = writePiCachePackage(join(root, ".cache", "pi"), "0.1.0");
        const options = baseOptions(root, cwd, new MockPrompts());

        await runDoctor(options);
        expect(existsSync(stale)).toBe(true);
        await runDoctor({ ...options, ...parseDoctorArgs(["--fix"]) });
        expect(existsSync(stale)).toBe(false);
        expect(existsSync(current)).toBe(true);
        await runDoctor({ ...options, ...parseDoctorArgs(["--force"]) });
        expect(existsSync(current)).toBe(false);
    });

    it("keeps unverifiable Pi caches with --fix when npm is unavailable", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const cache = writePiCachePackage(join(root, ".pi", "cache"), "0.0.9");
        writeFileSync(join(cache, "package.json"), '{"name":"@cortexkit/pi-magic-context"}');
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);

        await runDoctor({
            ...options,
            ...parseDoctorArgs(["--fix"]),
            deps: { ...options.deps, getLatestNpmVersion: () => null },
        });

        expect(existsSync(cache)).toBe(true);
        expect(prompts.messages.join("\n")).toContain(
            "Pi extension cache version check unavailable",
        );
    });

    it.each([
        ["cache file", null, "/usr/bin/node", "node"],
        ["Pi database", "Pi", "node\u0000/bin/pi\u0000", "Pi"],
        ["Oh My Pi database", "Oh My Pi", "/usr/bin/omp", "Oh My Pi"],
    ])("keeps Pi caches when a %s is in use", async (_target, dbHost, command, name) => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const cache = writePiCachePackage(join(root, ".pi", "cache"), "0.0.9");
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        const db = join(root, ".local", "share", "cortexkit", "magic-context", "context.db");

        await runDoctor({
            ...options,
            force: true,
            deps: {
                ...options.deps,
                probeCacheUse: (targets) => {
                    if (targets.directories.length) {
                        expect(targets).toEqual({ files: [], directories: [cache] });
                        return dbHost ? { status: "free" } : { status: "in_use", pids: [1234] };
                    }
                    expect(targets).toEqual({
                        files: [db, `${db}-wal`, `${db}-shm`],
                        directories: [],
                    });
                    return { status: "in_use", pids: [1234] };
                },
                readProcessCommand: () => command,
            },
        });

        expect(existsSync(cache)).toBe(true);
        expect(prompts.messages.join("\n")).toContain(`${name} (PID 1234)`);
        expect(prompts.messages.join("\n")).toContain("Quit Pi");
    });

    it.each([
        "OpenCode holder",
        "unavailable lsof",
    ])("handles an %s without mistaking it for a running Pi", async (scenario) => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const cache = writePiCachePackage(join(root, ".pi", "cache"), "0.0.9");
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        const unavailable = scenario === "unavailable lsof";
        const lookedUpPids: number[] = [];

        await runDoctor({
            ...options,
            force: true,
            deps: {
                ...options.deps,
                probeCacheUse: ({ files }) => {
                    if (!files.length) return { status: "free" };
                    return unavailable
                        ? { status: "unknown", reason: "could not run lsof (ENOENT)" }
                        : { status: "in_use", pids: [4321] };
                },
                readProcessCommand: (pid) => {
                    lookedUpPids.push(pid);
                    return "/usr/bin/opencode serve";
                },
            },
        });

        expect(existsSync(cache)).toBe(unavailable);
        expect(lookedUpPids).toEqual(unavailable ? [] : [4321]);
        if (unavailable) expect(prompts.messages.join("\n")).toContain("could not run lsof");
    });

    it.each([
        { spec: "beta", channelVersion: "0.50.0-beta.1", cached: "0.50.0-beta.1", removed: false },
        { spec: "next", channelVersion: "0.50.0-beta.2", cached: "0.50.0-beta.10", removed: false },
        { spec: "beta", channelVersion: "0.50.0-beta.10", cached: "0.50.0-beta.2", removed: true },
        { spec: "beta", channelVersion: null, cached: "0.50.0-beta.1", removed: false },
        { spec: "^0.50.0", channelVersion: null, cached: "0.50.1", removed: false },
    ])("Pi cache version: @$spec (registry $channelVersion), cached $cached, removed=$removed", async ({
        spec,
        channelVersion,
        cached,
        removed,
    }) => {
        const root = makeTempRoot();
        const cwd = join(root, "project");
        const agent = setEnv(root, cwd);
        writeHealthyFiles(agent, cwd);
        writeFileSync(
            join(agent, "settings.json"),
            JSON.stringify({ packages: [`npm:@cortexkit/pi-magic-context@${spec}`] }),
        );
        const cache = writePiCachePackage(join(root, ".pi", "cache"), cached);
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        const lookedUp: string[] = [];

        await runDoctor({
            ...options,
            fix: true,
            deps: {
                ...options.deps,
                getLatestNpmVersion: (...args: string[]) => {
                    const [tag] = args;
                    lookedUp.push(tag ?? "latest");
                    return tag === undefined ? "0.49.74" : channelVersion;
                },
            },
        });

        expect(existsSync(cache)).toBe(!removed);
        const output = prompts.messages.join("\n");
        expect(output.includes("Stale Pi extension cache found")).toBe(removed);
        expect(output.includes("version check unavailable; preserving cached packages")).toBe(
            channelVersion === null,
        );
        expect([...new Set(lookedUp)]).toEqual(
            spec.startsWith("^") ? ["latest"] : ["latest", spec],
        );
    });

    it("leaves a linked Pi scope alone and still clears a real stale Pi cache", async () => {
        const root = makeTempRoot();
        const cwd = join(root, "project");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const source = join(root, "source", "pi-magic-context");
        const linkedScope = join(cwd, ".pi", "npm", "node_modules", "@cortexkit");
        mkdirSync(source, { recursive: true });
        mkdirSync(dirname(linkedScope), { recursive: true });
        writeFileSync(
            join(source, "package.json"),
            JSON.stringify({ name: "@cortexkit/pi-magic-context", version: "0.49.66" }),
        );
        const marker = join(source, "unsaved.txt");
        writeFileSync(marker, "uncached source file");
        symlinkSync(dirname(source), linkedScope, "junction");
        const realCache = writePiCachePackage(join(root, ".pi", "cache"), "0.49.66");
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);

        await runDoctor({
            ...options,
            fix: true,
            deps: {
                ...options.deps,
                getPiVersion: () => "0.83.0",
                getLatestNpmVersion: () => "0.49.74",
            },
        });

        expect(existsSync(marker)).toBe(true);
        expect(existsSync(realCache)).toBe(false);
        expect(prompts.messages.join("\n")).toContain(`Cleared Pi extension cache: ${realCache}`);
        expect(prompts.messages.join("\n")).toContain(`Left ${linkedScope} alone`);
        expect(prompts.messages.join("\n")).not.toContain(
            `Cleared Pi extension cache: ${linkedScope}`,
        );
    });

    it("leaves a linked Pi package itself in place along with its target", async () => {
        const root = makeTempRoot();
        const cwd = join(root, "project");
        writeHealthyFiles(setEnv(root, cwd), cwd);
        const cache = writePiCachePackage(join(root, ".pi", "cache"), "0.49.66");
        const source = join(root, "source");
        renameSync(cache, source);
        symlinkSync(source, cache, "junction");
        const prompts = new MockPrompts();

        await runDoctor({ ...baseOptions(root, cwd, prompts), force: true });

        expect(existsSync(join(source, "package.json"))).toBe(true);
        expect(existsSync(cache)).toBe(true);
        expect(prompts.messages.join("\n")).toContain(`Left ${cache} alone`);
    });

    it("rechecks the Pi cache after a probe replaces its parent with a link", async () => {
        const root = makeTempRoot();
        const cwd = join(root, "project");
        writeHealthyFiles(setEnv(root, cwd), cwd);
        const cache = writePiCachePackage(join(root, ".pi", "cache"), "0.49.66");
        const scope = dirname(cache);
        const source = join(root, "source");
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);

        await runDoctor({
            ...options,
            force: true,
            deps: {
                ...options.deps,
                probeCacheUse: ({ directories }) => {
                    if (directories.includes(cache)) {
                        renameSync(scope, source);
                        symlinkSync(source, scope, "junction");
                    }
                    return { status: "free" };
                },
            },
        });

        expect(existsSync(join(source, "pi-magic-context", "package.json"))).toBe(true);
        expect(prompts.messages.join("\n")).toContain(`Left ${cache} alone`);
    });

    it("clears stale caches under PI_CODING_AGENT_DIR's parent without touching HOME/.pi/cache", async () => {
        const root = makeTempRoot();
        const home = join(root, "home");
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = join(root, "isolated", "agent");
        process.env.HOME = home;
        process.env.PI_CODING_AGENT_DIR = agentDir;
        process.env.XDG_DATA_HOME = join(root, "data");
        process.env.XDG_CACHE_HOME = join(root, "cache");
        process.env.XDG_CONFIG_HOME = join(root, "config");
        mkdirSync(agentDir, { recursive: true });
        mkdirSync(join(process.env.XDG_CONFIG_HOME, "cortexkit"), { recursive: true });
        mkdirSync(join(cwd, ".cortexkit"), { recursive: true });
        writeHealthyFiles(agentDir, cwd);
        const isolatedCachePlugin = writePiCachePackage(join(root, "isolated", "cache"), "9.9.9");
        const homeCachePlugin = writePiCachePackage(join(home, ".pi", "cache"), "9.9.9");
        const prompts = new MockPrompts();

        const code = await runDoctor({
            ...baseOptions(root, cwd, prompts),
            force: true,
        });

        expect(code).toBe(0);
        expect(existsSync(isolatedCachePlugin)).toBe(false);
        expect(existsSync(homeCachePlugin)).toBe(true);
        expect(prompts.messages.join("\n")).toContain(
            `Cleared Pi extension cache: ${isolatedCachePlugin}`,
        );
    });

    it("reports an unknown CLI version as info instead of pass-current", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);

        const code = await runDoctor({
            ...options,
            deps: {
                ...options.deps,
                selfVersion: () => "unknown",
            },
        });

        expect(code).toBe(0);
        const output = prompts.messages.join("\n");
        expect(output).toContain(
            "INFO Magic Context for Pi CLI version unknown; npm latest is v0.1.0",
        );
        expect(output).not.toContain("PASS Magic Context for Pi CLI vunknown is current");
    });

    it("sanitizes invalid-scheme embedding endpoints before printing them", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        writeFileSync(
            join(root, ".config", "cortexkit", "magic-context.jsonc"),
            JSON.stringify({
                embedding: {
                    provider: "openai-compatible",
                    endpoint: "ftp://user:pass@example.com/v1?api_key=secret",
                    model: "text-embedding-3-small",
                },
            }),
        );
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        const code = await runDoctor({
            ...options,
            deps: {
                ...options.deps,
                probeEmbeddingEndpoint: async () => ({
                    kind: "invalid_scheme",
                    endpoint: "ftp://user:pass@example.com/v1?api_key=secret",
                }),
            },
        });

        expect(code).toBe(1);
        const output = prompts.messages.join("\n");
        expect(output).toContain("ftp://example.com/v1");
        expect(output).not.toContain("user:pass");
        expect(output).not.toContain("api_key=secret");
    });

    it("checks Copilot reasoning configuration in the Pi historian block", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        writeFileSync(
            join(root, ".config", "cortexkit", "magic-context.jsonc"),
            JSON.stringify({
                embedding: { provider: "local" },
                historian: {
                    opencode: {
                        model: { model: "github-copilot/opencode-only", variant: "high" },
                    },
                    pi: { model: "github-copilot/gpt-5.4" },
                },
            }),
        );
        const prompts = new MockPrompts();

        const code = await runDoctor(baseOptions(root, cwd, prompts));

        expect(code).toBe(0);
        const output = prompts.messages.join("\n");
        expect(output).toContain(
            'WARN historian.model "github-copilot/gpt-5.4" is a GitHub Copilot reasoning model',
        );
        expect(output).not.toContain('github-copilot/opencode-only" is a GitHub Copilot');
    });

    it("reports a Pi historian chain with no listed model, naming the closest listed model", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        writeFileSync(
            join(root, ".config", "cortexkit", "magic-context.jsonc"),
            JSON.stringify({
                embedding: { provider: "local" },
                historian: {
                    pi: {
                        model: "googl/antigravity-gemini-3.8-flash",
                        fallback_models: ["ollama-cloud/deepseek-v4-flash:0731"],
                    },
                },
                dreamer: {
                    pi: { model: "googl/antigravity-gemini-3.8-flash" },
                    tasks: { curate: { schedule: "0 4 * * 0" }, verify: { schedule: "" } },
                },
            }),
        );
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        options.deps = {
            ...options.deps,
            listPiModels: () => [
                "google-antigravity/antigravity-gemini-3.8-flash",
                "ollama-cloud/deepseek-v4.1-flash",
            ],
        };

        const code = await runDoctor(options);

        expect(code).toBe(1);
        const output = prompts.messages.join("\n");
        expect(output).toContain(
            "FAIL Pi historian has no model Pi lists, so it will not run: historian: googl/antigravity-gemini-3.8-flash (did you mean google-antigravity/antigravity-gemini-3.8-flash?), ollama-cloud/deepseek-v4-flash:0731 (did you mean ollama-cloud/deepseek-v4.1-flash?)",
        );
        expect(output).toContain("WARN Pi dreamer task curate has no model Pi lists");
        // An unscheduled task cannot run, so its chain is not reported.
        expect(output).not.toContain("dreamer task verify");
    });

    it("fails each model setting that lacks a provider, naming the key but not the value", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        writeFileSync(
            join(root, ".config", "cortexkit", "magic-context.jsonc"),
            JSON.stringify({
                embedding: { provider: "local" },
                historian: {
                    pi: {
                        model: "gpt-5-secret",
                        fallback_models: ["ollama-cloud/deepseek-v4.1-flash", "/nope"],
                    },
                },
                dreamer: {
                    pi: {
                        model: "ollama-cloud/deepseek-v4.1-flash",
                        tasks: { curate: { model: "ollama-cloud/" } },
                    },
                },
            }),
        );
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        options.deps = {
            ...options.deps,
            listPiModels: () => ["ollama-cloud/deepseek-v4.1-flash"],
        };

        const code = await runDoctor(options);

        expect(code).toBe(1);
        const output = prompts.messages.join("\n");
        expect(output).toContain(
            "FAIL historian.pi.model: use provider/model. Summaries may use a different model or be unavailable.",
        );
        expect(output).toContain(
            "FAIL historian.pi.fallback_models[1]: use provider/model. This fallback is ignored.",
        );
        expect(output).toContain(
            "FAIL dreamer.pi.tasks.curate.model: use provider/model. Dreamer skips the curate task until this is fixed.",
        );
        expect(output).not.toContain("dreamer.pi.model");
        expect(output).not.toContain("gpt-5-secret");
    });

    it("reports the historian chain that resolves in Pi's model list", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        writeFileSync(
            join(root, ".config", "cortexkit", "magic-context.jsonc"),
            JSON.stringify({
                embedding: { provider: "local" },
                historian: {
                    pi: {
                        model: "google/antigravity-gemini-3.8-flash",
                        fallback_models: ["google-antigravity/antigravity-gemini-3.8-flash"],
                    },
                },
                dreamer: { disable: true },
            }),
        );
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        options.deps = {
            ...options.deps,
            listPiModels: () => ["google-antigravity/antigravity-gemini-3.8-flash"],
        };

        await runDoctor(options);

        expect(prompts.messages.join("\n")).toContain(
            "PASS Pi historian model chain resolves: google-antigravity/antigravity-gemini-3.8-flash",
        );
    });

    it("sanitizes thrown embedding probe errors before printing them", async () => {
        const root = makeTempRoot();
        const cwd = makeTempRoot("mc-pi-doctor-cwd-");
        const agentDir = setEnv(root, cwd);
        writeHealthyFiles(agentDir, cwd);
        writeFileSync(
            join(root, ".config", "cortexkit", "magic-context.jsonc"),
            JSON.stringify({
                embedding: {
                    provider: "openai-compatible",
                    endpoint: "https://example.com/v1",
                    model: "text-embedding-3-small",
                },
            }),
        );
        const prompts = new MockPrompts();
        const options = baseOptions(root, cwd, prompts);
        const code = await runDoctor({
            ...options,
            deps: {
                ...options.deps,
                probeEmbeddingEndpoint: async () => {
                    throw new Error("token=abc123 from /Users/alice/private");
                },
            },
        });

        expect(code).toBe(1);
        const output = prompts.messages.join("\n");
        expect(output).toContain("Embedding probe threw: token=<REDACTED:token>");
        expect(output).toContain("/Users/<USER>/private");
        expect(output).not.toContain("alice");
        expect(output).not.toContain("token=abc123");
    });
});
