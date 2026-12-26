import { afterEach, describe, expect, it } from "bun:test";
import {
    existsSync,
    mkdirSync,
    readFileSync,
    realpathSync,
    rmSync,
    symlinkSync,
    writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { recordDreamerTickFailure } from "@magic-context/core/features/magic-context/dreamer/tick-failure";
import { openDatabase } from "@magic-context/core/features/magic-context/storage";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import { version as cliVersion } from "../../package.json";
import { inspectMagicContextLogs } from "../lib/log-lines";
import type { PromptIO, PromptSpinner, SelectOption } from "../lib/prompts";
import { isInstalledPluginOutdated, type RunOmpDoctorOptions, runDoctor } from "./doctor-omp";

class MockPrompts implements PromptIO {
    readonly messages: string[] = [];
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
    outro(): void {}
    note(): void {}
    spinner(): PromptSpinner {
        return { start: () => {}, stop: () => {}, message: () => {} };
    }
    async confirm(): Promise<boolean> {
        return false;
    }
    async text(): Promise<string> {
        return "test";
    }
    async selectOne(_message: string, options: SelectOption[]): Promise<string> {
        return options[0]?.value ?? "";
    }
    async selectMany(_message: string, options: SelectOption[]): Promise<string[]> {
        return options.map((option) => option.value);
    }
    async selectAutocomplete(_message: string, options: SelectOption[]): Promise<string> {
        return options[0]?.value ?? "";
    }
}

const roots: string[] = [];
const original = {
    HOME: process.env.HOME,
    XDG_CONFIG_HOME: process.env.XDG_CONFIG_HOME,
    XDG_DATA_HOME: process.env.XDG_DATA_HOME,
    XDG_CACHE_HOME: process.env.XDG_CACHE_HOME,
    PI_CODING_AGENT_DIR: process.env.PI_CODING_AGENT_DIR,
    PI_CONFIG_FILES: process.env.PI_CONFIG_FILES,
};

afterEach(() => {
    for (const [key, value] of Object.entries(original)) {
        if (value === undefined) delete process.env[key];
        else process.env[key] = value;
    }
    for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

function healthyOmpFixture() {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-doctor-"));
    roots.push(root);
    const agentDir = join(root, ".omp", "agent");
    const pluginDir = join(root, "plugin");
    const configDir = join(root, ".config", "cortexkit");
    mkdirSync(agentDir, { recursive: true });
    mkdirSync(pluginDir, { recursive: true });
    mkdirSync(configDir, { recursive: true });
    writeFileSync(
        join(pluginDir, "package.json"),
        JSON.stringify({ omp: { extensions: ["./dist/index.js"] } }),
    );
    writeFileSync(join(configDir, "magic-context.jsonc"), "{}\n");
    process.env.HOME = root;
    process.env.PI_CODING_AGENT_DIR = agentDir;
    process.env.XDG_CONFIG_HOME = join(root, ".config");
    // Redirect explicitly: Bun caches os.homedir(), so deleting this can
    // make integrity_check reach the user's real context.db.
    process.env.XDG_DATA_HOME = join(root, ".local", "share");

    const options = (version: string, ompVersion = "17.1.7"): RunOmpDoctorOptions => ({
        cwd: root,
        deps: {
            detectOmpBinary: () => ({ path: "/fake/omp", source: "path" }),
            getOmpVersion: () => ompVersion,
            listOmpPlugins: () => [
                { name: "@cortexkit/pi-magic-context", version, enabled: true, path: pluginDir },
            ],
            getOmpSetting: ((_path: string, key: string) =>
                key === "compaction.enabled" ? false : "off") as never,
            runOmpCommand: (_path, args) => {
                expect(args).toEqual(["config", "path"]);
                return { ok: true, stdout: `${agentDir}/./`, stderr: "" };
            },
        },
    });
    return { root, options };
}

describe("OMP plugin version comparison", () => {
    it.each([
        ["0.49.25", "0.49.100", true],
        ["0.49.100", "0.49.100", false],
        ["0.49.100", "0.49.99", false],
        ["0.49.100-beta.2", "0.49.100-beta.10", true],
        ["0.49.100-beta.10", "0.49.100", true],
        ["0.49.100", "0.49.100-beta.10", false],
        ["0.49.100+plugin", "0.49.100+cli", false],
        ["unknown", "0.49.100", false],
        ["0.49.25", "unknown", false],
        ["reported 0.49.25", "0.49.100", false],
    ])("plugin %s older than CLI %s: %s", (installed, cli, expected) => {
        expect(isInstalledPluginOutdated(installed, cli)).toBe(expected);
    });
});

describe("OMP doctor", () => {
    it("warns without failing for Codex WebSocket follow-ups on Oh My Pi 17.1.7 through 18.4.3", async () => {
        const { options } = healthyOmpFixture();
        for (const version of ["17.1.7", "18.4.3"]) {
            const prompts = new MockPrompts();
            expect(await runDoctor({ ...options(cliVersion, version), prompts })).toBe(0);
            expect(prompts.messages).toContain(
                `warn:WARN Oh My Pi ${version}: Magic Context refuses ChatGPT (Codex) WebSocket follow-ups on this version. Run \`omp update\` or turn off WebSockets with \`omp config set providers.openaiWebsockets off\`.`,
            );
        }
    });

    it("does not warn about Codex WebSocket follow-ups on Oh My Pi 18.4.4 and newer", async () => {
        const { options } = healthyOmpFixture();
        for (const version of ["18.4.4", "19.4.3"]) {
            const prompts = new MockPrompts();
            expect(await runDoctor({ ...options(cliVersion, version), prompts })).toBe(0);
            expect(prompts.messages.join("\n")).not.toContain("Codex) WebSocket follow-ups");
        }
    });

    it("warns about an old store until the shared one is there", async () => {
        const { root, options } = healthyOmpFixture();
        const dataDir = join(root, ".local", "share");
        const oldDir = join(dataDir, "opencode", "storage", "plugin", "magic-context");
        const sharedDir = join(dataDir, "cortexkit", "magic-context");
        mkdirSync(oldDir, { recursive: true });
        writeFileSync(join(oldDir, "context.db"), "old data");
        const warning = async () => {
            const prompts = new MockPrompts();
            await runDoctor({ ...options(cliVersion), prompts });
            return prompts.messages.filter((line) => line.includes("The next start"));
        };
        const [line, ...rest] = await warning();
        expect(line).toStartWith("warn:WARN ");
        expect(line).toContain(join(oldDir, "context.db"));
        expect(rest).toEqual([]);
        mkdirSync(sharedDir, { recursive: true });
        writeFileSync(join(sharedDir, "context.db"), "");
        expect(await warning()).toEqual([]);
    });

    const agentIdentityWarning = (version: string) =>
        `warn:WARN Oh My Pi ${version}: this version does not tell extensions which sessions are spawned task agents, so Magic Context manages every spawned agent as a full session, with its own history summaries and memory. Run \`omp update\` to get 18.3.2 or newer.`;

    it("warns without failing that spawned task agents are full sessions on Oh My Pi 17.1.7 through 18.3.1", async () => {
        const { options } = healthyOmpFixture();
        for (const version of ["17.1.7", "18.2.6", "18.3.1"]) {
            const prompts = new MockPrompts();
            expect(await runDoctor({ ...options(cliVersion, version), prompts })).toBe(0);
            expect(prompts.messages).toContain(agentIdentityWarning(version));
        }
    });

    it("does not warn about spawned task agents on Oh My Pi 18.3.2 and newer", async () => {
        const { options } = healthyOmpFixture();
        for (const version of ["18.3.2", "18.4.4", "19.4.3"]) {
            const prompts = new MockPrompts();
            expect(await runDoctor({ ...options(cliVersion, version), prompts })).toBe(0);
            expect(prompts.messages.join("\n")).not.toContain("spawned task agents");
        }
    });

    it("shows the spawned task agent and Codex WebSocket warnings together on Oh My Pi 18.3.1", async () => {
        const { options } = healthyOmpFixture();
        const prompts = new MockPrompts();
        expect(await runDoctor({ ...options(cliVersion, "18.3.1"), prompts })).toBe(0);
        expect(prompts.messages).toContain(agentIdentityWarning("18.3.1"));
        expect(prompts.messages).toContain(
            "warn:WARN Oh My Pi 18.3.1: Magic Context refuses ChatGPT (Codex) WebSocket follow-ups on this version. Run `omp update` or turn off WebSockets with `omp config set providers.openaiWebsockets off`.",
        );
    });

    it.each([
        true,
        false,
    ])("reports an order-dependent exact tokenizer only with both installed targets (complete=%s)", async (complete) => {
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-tokenizer-"));
        roots.push(root);
        process.env.HOME = root;
        delete process.env.PI_CONFIG_FILES;
        process.env.XDG_CONFIG_HOME = join(root, "config");
        process.env.XDG_DATA_HOME = join(root, "data");
        process.env.XDG_CACHE_HOME = join(root, "cache");
        const agentDir = join(root, ".omp", "agent");
        process.env.PI_CODING_AGENT_DIR = agentDir;
        const configDir = join(process.env.XDG_CONFIG_HOME, "cortexkit");
        mkdirSync(configDir, { recursive: true });
        writeFileSync(join(configDir, "magic-context.jsonc"), "{}\n");
        const actual = join(root, "actual");
        const link = join(root, "link");
        mkdirSync(actual);
        symlinkSync(actual, link, "junction");
        writeFileSync(
            join(actual, "package.json"),
            JSON.stringify({ omp: { extensions: ["./entry.mjs"] } }),
        );
        writeFileSync(join(actual, "entry.mjs"), "export {};");
        const tokenizer = join(
            process.env.XDG_CACHE_HOME,
            "opencode",
            "node_modules",
            "ai-tokenizer",
        );
        mkdirSync(tokenizer, { recursive: true });
        writeFileSync(
            join(tokenizer, "package.json"),
            JSON.stringify({
                exports: {
                    ".": { import: "./index.mjs" },
                    "./encoding/claude": { import: "./claude.mjs" },
                },
            }),
        );
        writeFileSync(
            join(tokenizer, "claude.mjs"),
            "throw new Error('do not import the encoding');",
        );
        if (complete)
            writeFileSync(
                join(tokenizer, "index.mjs"),
                "throw new Error('do not import the package');",
            );

        const prompts = new MockPrompts();
        const code = await runDoctor({
            cwd: root,
            prompts,
            deps: {
                detectOmpBinary: () => ({ path: join(root, "bin", "omp"), source: "path" }),
                getOmpVersion: () => "18.19.0",
                listOmpPlugins: () => [
                    {
                        name: "@cortexkit/pi-magic-context",
                        version: "0.49.93",
                        enabled: true,
                        path: link,
                    },
                ],
                getOmpSetting: ((_path: string, key: string) =>
                    key === "compaction.enabled" ? false : "off") as never,
                runOmpCommand: () => ({ ok: true, stdout: agentDir, stderr: "" }),
            },
        });
        expect(code).toBe(0);
        const findings = prompts.messages.filter((line) => line.includes("Exact tokenizer"));
        expect(findings).toHaveLength(1);
        const entry = realpathSync(join(actual, "entry.mjs"));
        if (complete) {
            expect(findings[0]).toContain(
                `info:INFO Exact tokenizer is not reachable from ${entry} by synchronous resolution`,
            );
            expect(findings[0]).toContain("if preload runs before the first token count");
        } else {
            expect(findings[0]).toContain(
                `warn:WARN Exact tokenizer is not reachable from ${entry}`,
            );
            expect(findings[0]).toContain("Token counts are approximate");
        }
    });

    it.each([
        "without flags",
        "--fix",
        "--force",
    ])("accepts a healthy OMP installation %s", async (mode) => {
        const { root, options } = healthyOmpFixture();
        const prompts = new MockPrompts();

        const code = await runDoctor({
            ...options(cliVersion),
            prompts,
            fix: mode === "--fix",
            force: mode === "--force",
        });

        expect(code).toBe(0);
        expect(prompts.messages.join("\n")).toContain("OMP 17.1.7 detected");
        expect(prompts.messages).toContain(
            `success:PASS @cortexkit/pi-magic-context ${cliVersion} is enabled`,
        );
        expect(prompts.messages.join("\n")).toContain(
            `warn:WARN Magic Context storage is at ${join(root, ".local", "share", "cortexkit", "magic-context")}, outside the folder Engram backs up (~/.local/share/cortexkit/magic-context). It is not included in CortexKit backups.`,
        );
        expect(prompts.messages.join("\n")).toContain("FAIL 0");
        const guidance = prompts.messages.find((message) =>
            message.includes("omp plugin install @cortexkit/pi-magic-context@latest"),
        );
        if (mode === "without flags") expect(guidance).toBeUndefined();
        else expect(guidance).toContain("restart running Oh My Pi sessions");
        expect(
            prompts.messages.some((message) => message.includes("config repairs need --force")),
        ).toBe(mode === "--fix");
    });

    it("warns about an outdated OMP plugin without failing plain doctor", async () => {
        const { options } = healthyOmpFixture();
        const current = new MockPrompts();
        const outdated = new MockPrompts();
        expect(await runDoctor({ ...options(cliVersion), prompts: current })).toBe(0);
        expect(await runDoctor({ ...options("0.49.25"), prompts: outdated })).toBe(0);

        expect(outdated.messages).toContain(
            `warn:WARN @cortexkit/pi-magic-context 0.49.25 is older than Magic Context CLI ${cliVersion}. Run \`omp plugin install @cortexkit/pi-magic-context@latest\`, then restart running Oh My Pi sessions.`,
        );
        expect(outdated.messages).not.toContain(
            "success:PASS @cortexkit/pi-magic-context 0.49.25 is enabled",
        );
        const summary = current.messages
            .find((line) => line.startsWith("message:Summary:"))
            ?.match(/PASS (\d+) \/ WARN (\d+) \/ FAIL 0$/);
        expect(summary).toBeDefined();
        expect(outdated.messages).toContain(
            `message:Summary: PASS ${Number(summary?.[1]) - 1} / WARN ${Number(summary?.[2]) + 1} / FAIL 0`,
        );
    });

    it("includes the outdated plugin warning in the OMP issue report", async () => {
        const { root, options } = healthyOmpFixture();
        const code = await runDoctor({
            ...options("0.49.25"),
            issue: true,
            report: "omp-diagnostics.md",
            prompts: new MockPrompts(),
        });

        expect(code).toBe(0);
        expect(readFileSync(join(root, "omp-diagnostics.md"), "utf-8")).toContain(
            `- WARN: @cortexkit/pi-magic-context 0.49.25 is older than Magic Context CLI ${cliVersion}. Run \`omp plugin install @cortexkit/pi-magic-context@latest\`, then restart running Oh My Pi sessions.`,
        );
    });

    it("does not fail or run OMP checks when Magic Context is not installed", async () => {
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-doctor-uninstalled-"));
        roots.push(root);
        const agentDir = join(root, ".omp", "agent");
        const configDir = join(root, ".config", "cortexkit");
        mkdirSync(agentDir, { recursive: true });
        mkdirSync(configDir, { recursive: true });
        writeFileSync(join(configDir, "magic-context.jsonc"), "{}\n");
        process.env.HOME = root;
        process.env.PI_CODING_AGENT_DIR = agentDir;
        process.env.XDG_CONFIG_HOME = join(root, ".config");
        process.env.XDG_DATA_HOME = join(root, ".local", "share");
        const prompts = new MockPrompts();

        const code = await runDoctor({
            cwd: root,
            prompts,
            deps: {
                detectOmpBinary: () => ({ path: "/fake/omp", source: "path" }),
                getOmpVersion: () => "17.0.0",
                listOmpPlugins: () => [],
                getOmpSetting: (() => {
                    throw new Error("OMP settings should not be checked without the plugin");
                }) as never,
                runOmpCommand: () => {
                    throw new Error("OMP configuration should not be checked without the plugin");
                },
            },
        });

        expect(code).toBe(0);
        expect(prompts.messages).toContain(
            "info:INFO Oh My Pi 17.0.0 found; Magic Context is not installed there (run setup to add it)",
        );
        expect(
            prompts.messages.filter((message) => message.startsWith("info:INFO Oh My Pi ")),
        ).toHaveLength(1);
        expect(prompts.messages.filter((message) => message.startsWith("error:"))).toHaveLength(0);
        expect(prompts.messages.join("\n")).toContain("FAIL 0");
    });

    it("still fails when Magic Context is installed on an old OMP version", async () => {
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-doctor-old-version-"));
        roots.push(root);
        const agentDir = join(root, ".omp", "agent");
        const pluginDir = join(root, "plugin");
        const configDir = join(root, ".config", "cortexkit");
        mkdirSync(agentDir, { recursive: true });
        mkdirSync(pluginDir, { recursive: true });
        mkdirSync(configDir, { recursive: true });
        writeFileSync(
            join(pluginDir, "package.json"),
            JSON.stringify({ omp: { extensions: ["./dist/index.js"] } }),
        );
        writeFileSync(join(configDir, "magic-context.jsonc"), "{}\n");
        process.env.HOME = root;
        process.env.PI_CODING_AGENT_DIR = agentDir;
        process.env.XDG_CONFIG_HOME = join(root, ".config");
        process.env.XDG_DATA_HOME = join(root, ".local", "share");
        const prompts = new MockPrompts();

        const code = await runDoctor({
            cwd: root,
            prompts,
            deps: {
                detectOmpBinary: () => ({ path: "/fake/omp", source: "path" }),
                getOmpVersion: () => "17.0.0",
                listOmpPlugins: () => [
                    {
                        name: "@cortexkit/pi-magic-context",
                        version: "0.33.0",
                        enabled: true,
                        path: pluginDir,
                    },
                ],
                getOmpSetting: ((_path: string, key: string) =>
                    key === "compaction.enabled" ? false : "off") as never,
                runOmpCommand: () => ({ ok: true, stdout: agentDir, stderr: "" }),
            },
        });

        expect(code).toBe(1);
        expect(prompts.messages.join("\n")).toContain(
            "OMP 17.0.0 is older than tested minimum 17.1.7",
        );
        expect(prompts.messages.join("\n")).not.toContain("Codex) WebSocket follow-ups");
        expect(prompts.messages.join("\n")).not.toContain("spawned task agents");
    });

    /**
     * A maintenance pass that stops before its work leaves no failed task and
     * no changed schedule row, so the doctor is where a user can find out that
     * the background maintenance is not running at all (issue 496).
     */
    it("reports a background maintenance pass that stopped before its work", async () => {
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-doctor-tick-"));
        roots.push(root);
        const agentDir = join(root, ".omp", "agent");
        const pluginDir = join(root, "plugin");
        const configDir = join(root, ".config", "cortexkit");
        const storageDir = join(root, ".local", "share", "cortexkit", "magic-context");
        mkdirSync(agentDir, { recursive: true });
        mkdirSync(pluginDir, { recursive: true });
        mkdirSync(configDir, { recursive: true });
        mkdirSync(storageDir, { recursive: true });
        writeFileSync(
            join(pluginDir, "package.json"),
            JSON.stringify({ omp: { extensions: ["./dist/index.js"] } }),
        );
        writeFileSync(join(configDir, "magic-context.jsonc"), "{}\n");
        process.env.HOME = root;
        process.env.PI_CODING_AGENT_DIR = agentDir;
        process.env.XDG_CONFIG_HOME = join(root, ".config");
        process.env.XDG_DATA_HOME = join(root, ".local", "share");
        const seeded = openDatabase({ dbPath: join(storageDir, "context.db") });
        if (!seeded) throw new Error("could not create the test context database");
        recordDreamerTickFailure(seeded, {
            at: Date.parse("2026-09-21T09:15:00.000Z"),
            stage: "message-history maintenance",
            message: "OpenCode orphan sweep cannot read a omp host store",
        });
        seeded.close();
        const prompts = new MockPrompts();

        const code = await runDoctor({
            cwd: root,
            prompts,
            deps: {
                detectOmpBinary: () => ({ path: "/fake/omp", source: "path" }),
                getOmpVersion: () => "17.1.7",
                listOmpPlugins: () => [
                    {
                        name: "@cortexkit/pi-magic-context",
                        version: "0.42.6",
                        enabled: true,
                        path: pluginDir,
                    },
                ],
                getOmpSetting: ((_path: string, key: string) =>
                    key === "compaction.enabled" ? false : "off") as never,
                runOmpCommand: () => ({ ok: true, stdout: agentDir, stderr: "" }),
            },
        });

        expect(code).toBe(0);
        const output = prompts.messages.join("\n");
        expect(output).toContain("MC-D09");
        expect(output).toContain("Background maintenance stopped in message-history maintenance");
        expect(output).not.toContain("Background maintenance completed its last pass");
    });

    it("reports a background maintenance pass that completed", async () => {
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-doctor-tick-ok-"));
        roots.push(root);
        const agentDir = join(root, ".omp", "agent");
        const pluginDir = join(root, "plugin");
        const configDir = join(root, ".config", "cortexkit");
        const storageDir = join(root, ".local", "share", "cortexkit", "magic-context");
        mkdirSync(agentDir, { recursive: true });
        mkdirSync(pluginDir, { recursive: true });
        mkdirSync(configDir, { recursive: true });
        mkdirSync(storageDir, { recursive: true });
        writeFileSync(
            join(pluginDir, "package.json"),
            JSON.stringify({ omp: { extensions: ["./dist/index.js"] } }),
        );
        writeFileSync(join(configDir, "magic-context.jsonc"), "{}\n");
        process.env.HOME = root;
        process.env.PI_CODING_AGENT_DIR = agentDir;
        process.env.XDG_CONFIG_HOME = join(root, ".config");
        process.env.XDG_DATA_HOME = join(root, ".local", "share");
        const seeded = openDatabase({ dbPath: join(storageDir, "context.db") });
        if (!seeded) throw new Error("could not create the test context database");
        seeded.close();
        const prompts = new MockPrompts();

        const code = await runDoctor({
            cwd: root,
            prompts,
            deps: {
                detectOmpBinary: () => ({ path: "/fake/omp", source: "path" }),
                getOmpVersion: () => "17.1.7",
                listOmpPlugins: () => [
                    {
                        name: "@cortexkit/pi-magic-context",
                        version: "0.42.6",
                        enabled: true,
                        path: pluginDir,
                    },
                ],
                getOmpSetting: ((_path: string, key: string) =>
                    key === "compaction.enabled" ? false : "off") as never,
                runOmpCommand: () => ({ ok: true, stdout: agentDir, stderr: "" }),
            },
        });

        expect(code).toBe(0);
        const output = prompts.messages.join("\n");
        expect(output).toContain("Background maintenance completed its last pass");
        expect(output).not.toContain("MC-D09");
    });

    it("reads the OMP legacy log when no Pi log exists", async () => {
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-doctor-log-"));
        roots.push(root);
        const agentDir = join(root, ".omp", "agent");
        const pluginDir = join(root, "plugin");
        const configDir = join(root, ".config", "cortexkit");
        const ompLog = join(root, "omp", "magic-context", "magic-context.log");
        mkdirSync(agentDir, { recursive: true });
        mkdirSync(pluginDir, { recursive: true });
        mkdirSync(configDir, { recursive: true });
        mkdirSync(join(root, "omp", "magic-context"), { recursive: true });
        writeFileSync(
            join(pluginDir, "package.json"),
            JSON.stringify({ omp: { extensions: ["./dist/index.js"] } }),
        );
        writeFileSync(join(configDir, "magic-context.jsonc"), "{}\n");
        writeFileSync(ompLog, "[2026-09-05T10:41:03.130Z] [magic-context][ses_omp] OMP started\n");
        process.env.HOME = root;
        process.env.PI_CODING_AGENT_DIR = agentDir;
        process.env.XDG_CONFIG_HOME = join(root, ".config");
        process.env.XDG_DATA_HOME = join(root, ".local", "share");
        const prompts = new MockPrompts();

        const code = await runDoctor({
            cwd: root,
            prompts,
            deps: {
                detectOmpBinary: () => ({ path: "/fake/omp", source: "path" }),
                getOmpVersion: () => "17.1.7",
                listOmpPlugins: () => [
                    {
                        name: "@cortexkit/pi-magic-context",
                        version: "0.41.3",
                        enabled: true,
                        path: pluginDir,
                    },
                ],
                getOmpSetting: ((_path: string, key: string) =>
                    key === "compaction.enabled" ? false : "off") as never,
                runOmpCommand: () => ({ ok: true, stdout: agentDir, stderr: "" }),
                inspectMagicContextLogs: (harness) =>
                    inspectMagicContextLogs(harness, {
                        tempDir: root,
                        storageDir: join(root, "storage"),
                        override: null,
                    }),
            },
        });

        expect(code).toBe(0);
        expect(prompts.messages.join("\n")).toContain(
            `OMP runtime log read: ${ompLog} (grammar=legacy, lines=1`,
        );
        expect(prompts.messages.join("\n")).not.toContain(
            join(root, "pi", "magic-context", "magic-context.log"),
        );
    });

    it("repairs a missing config when it is the only health finding", async () => {
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-doctor-config-only-"));
        roots.push(root);
        const agentDir = join(root, ".omp", "agent");
        const pluginDir = join(root, "plugin");
        mkdirSync(agentDir, { recursive: true });
        mkdirSync(pluginDir, { recursive: true });
        writeFileSync(
            join(pluginDir, "package.json"),
            JSON.stringify({ omp: { extensions: ["./dist/index.js"] } }),
        );
        process.env.HOME = root;
        process.env.PI_CODING_AGENT_DIR = agentDir;
        process.env.XDG_CONFIG_HOME = join(root, ".config");
        process.env.XDG_DATA_HOME = join(root, ".local", "share");
        const prompts = new MockPrompts();

        const code = await runDoctor({
            cwd: root,
            force: true,
            prompts,
            deps: {
                detectOmpBinary: () => ({ path: "/fake/omp", source: "path" }),
                getOmpVersion: () => "17.1.7",
                listOmpPlugins: () => [
                    {
                        name: "@cortexkit/pi-magic-context",
                        version: "0.35.1",
                        enabled: true,
                        path: pluginDir,
                    },
                ],
                getOmpSetting: ((_path: string, key: string) =>
                    key === "compaction.enabled" ? false : "off") as never,
                runOmpCommand: () => ({ ok: true, stdout: agentDir, stderr: "" }),
            },
        });

        expect(code).toBe(0);
        // Only $schema is written: explicit copies of every schema default would
        // pin them, so later default changes would never reach this user.
        expect(
            JSON.parse(
                readFileSync(join(root, ".config", "cortexkit", "magic-context.jsonc"), "utf-8"),
            ),
        ).toEqual({
            $schema:
                "https://raw.githubusercontent.com/cortexkit/magic-context/master/assets/magic-context.schema.json",
        });
        expect(prompts.messages.join("\n")).toContain("Wrote default Magic Context config");
    });

    it("writes an independent default config even when OMP is missing", async () => {
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-doctor-no-bin-"));
        roots.push(root);
        process.env.HOME = root;
        process.env.XDG_CONFIG_HOME = join(root, ".config");
        process.env.XDG_DATA_HOME = join(root, ".local", "share");
        delete process.env.PI_CODING_AGENT_DIR;
        const prompts = new MockPrompts();

        const code = await runDoctor({
            cwd: root,
            force: true,
            prompts,
            deps: { detectOmpBinary: () => null },
        });

        expect(code).toBe(1);
        expect(existsSync(join(root, ".config", "cortexkit", "magic-context.jsonc"))).toBe(true);
        expect(prompts.messages.join("\n")).toContain("Wrote default Magic Context config");
    });

    it("does not repair global settings through a project config override", async () => {
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-doctor-project-"));
        roots.push(root);
        const agentDir = join(root, ".omp", "agent");
        const pluginDir = join(root, "plugin");
        mkdirSync(join(root, ".omp"), { recursive: true });
        mkdirSync(agentDir, { recursive: true });
        mkdirSync(pluginDir, { recursive: true });
        mkdirSync(join(root, ".config", "cortexkit"), { recursive: true });
        writeFileSync(join(root, ".omp", "config.yml"), "compaction:\n  enabled: true\n");
        writeFileSync(
            join(pluginDir, "package.json"),
            JSON.stringify({ omp: { extensions: ["./dist/index.js"] } }),
        );
        writeFileSync(join(root, ".config", "cortexkit", "magic-context.jsonc"), "{}\n");
        process.env.HOME = root;
        process.env.PI_CODING_AGENT_DIR = agentDir;
        process.env.XDG_CONFIG_HOME = join(root, ".config");
        const calls: string[][] = [];
        const prompts = new MockPrompts();

        const code = await runDoctor({
            cwd: root,
            force: true,
            prompts,
            deps: {
                detectOmpBinary: () => ({ path: "/fake/omp", source: "path" }),
                getOmpVersion: () => "17.1.7",
                listOmpPlugins: () => [
                    {
                        name: "@cortexkit/pi-magic-context",
                        version: "0.33.0",
                        enabled: true,
                        path: pluginDir,
                    },
                ],
                getOmpSetting: ((_path: string, key: string) =>
                    key === "compaction.enabled" ? true : "mnemopi") as never,
                runOmpCommand: (_path, args) => {
                    calls.push(args);
                    return { ok: true, stdout: agentDir, stderr: "" };
                },
            },
        });

        expect(code).toBe(1);
        expect(calls.some((args) => args[0] === "config" && args[1] === "set")).toBe(false);
        expect(prompts.messages.join("\n")).toContain("automatic global repair is disabled");
    });
    it("rejects an array at the Magic Context config root", async () => {
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-doctor-array-"));
        roots.push(root);
        mkdirSync(join(root, ".config", "cortexkit"), { recursive: true });
        writeFileSync(join(root, ".config", "cortexkit", "magic-context.jsonc"), "[]\n");
        process.env.HOME = root;
        process.env.XDG_CONFIG_HOME = join(root, ".config");
        const prompts = new MockPrompts();

        const code = await runDoctor({
            cwd: root,
            prompts,
            deps: { detectOmpBinary: () => null },
        });

        expect(code).toBe(1);
        expect(prompts.messages.join("\n")).toContain("Invalid Magic Context config");
    });

    it("does not write a default config after a refused legacy migration", async () => {
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-doctor-migration-"));
        const cwd = createTestTempDirFromPath(join(tmpdir(), "mc-omp-doctor-cwd-"));
        roots.push(root, cwd);
        const piAgentDir = join(root, ".pi", "agent");
        const opencodeDir = join(root, ".config", "opencode");
        mkdirSync(piAgentDir, { recursive: true });
        mkdirSync(opencodeDir, { recursive: true });
        mkdirSync(join(cwd, ".cortexkit"), { recursive: true });
        writeFileSync(
            join(opencodeDir, "magic-context.jsonc"),
            JSON.stringify({ protected_tokens: 7 }),
        );
        writeFileSync(
            join(piAgentDir, "magic-context.jsonc"),
            JSON.stringify({ protected_tokens: 13 }),
        );
        writeFileSync(
            join(cwd, ".cortexkit", "magic-context.jsonc"),
            JSON.stringify({ enabled: true }),
        );
        process.env.HOME = root;
        process.env.XDG_CONFIG_HOME = join(root, ".config");
        process.env.PI_CODING_AGENT_DIR = piAgentDir;
        const prompts = new MockPrompts();

        const code = await runDoctor({
            cwd,
            force: true,
            prompts,
            deps: { detectOmpBinary: () => null },
        });

        expect(code).toBe(1);
        expect(existsSync(join(root, ".config", "cortexkit", "magic-context.jsonc"))).toBe(false);
        expect(prompts.messages.join("\n")).toContain(
            "Magic Context user config migration refused",
        );
        expect(prompts.messages.join("\n")).not.toContain("Wrote default Magic Context config");
    });
});

describe("OMP doctor Hide Secrets check", () => {
    /**
     * OMP install with Magic Context installed and enabled, built under
     * $TMPDIR/magic-context/omp-hide-secrets/ so the real ~/.omp is never read.
     * `userConfig` is the OMP agent config.yml content; undefined writes no
     * file, and `{ directory: true }` puts a directory there so reading fails.
     */
    async function runWithUserConfig(
        userConfig: string | undefined | { directory: true },
    ): Promise<{ code: number; messages: string[] }> {
        const parent = join(tmpdir(), "magic-context", "omp-hide-secrets");
        mkdirSync(parent, { recursive: true });
        const root = createTestTempDirFromPath(join(parent, "doctor-"));
        roots.push(root);
        const agentDir = join(root, ".omp", "agent");
        const pluginDir = join(root, "plugin");
        const configDir = join(root, ".config", "cortexkit");
        mkdirSync(agentDir, { recursive: true });
        mkdirSync(pluginDir, { recursive: true });
        mkdirSync(configDir, { recursive: true });
        writeFileSync(
            join(pluginDir, "package.json"),
            JSON.stringify({ omp: { extensions: ["./dist/index.js"] } }),
        );
        writeFileSync(join(configDir, "magic-context.jsonc"), "{}\n");
        const configPath = join(agentDir, "config.yml");
        if (typeof userConfig === "string") writeFileSync(configPath, userConfig);
        else if (userConfig) mkdirSync(configPath);
        // The secrets list lives in its own file; doctor must never echo it.
        writeFileSync(
            join(agentDir, "secrets.yml"),
            "- type: plain\n  content: sk-fixture-SECRET\n",
        );
        process.env.HOME = root;
        process.env.PI_CODING_AGENT_DIR = agentDir;
        process.env.XDG_CONFIG_HOME = join(root, ".config");
        process.env.XDG_DATA_HOME = join(root, ".local", "share");
        delete process.env.PI_CONFIG_FILES;
        const prompts = new MockPrompts();

        const code = await runDoctor({
            cwd: root,
            prompts,
            deps: {
                detectOmpBinary: () => ({ path: "/fake/omp", source: "path" }),
                getOmpVersion: () => "18.11.3",
                listOmpPlugins: () => [
                    {
                        name: "@cortexkit/pi-magic-context",
                        version: "0.49.9",
                        enabled: true,
                        path: pluginDir,
                    },
                ],
                getOmpSetting: ((_path: string, key: string) =>
                    key === "compaction.enabled" ? false : "off") as never,
                runOmpCommand: () => ({ ok: true, stdout: agentDir, stderr: "" }),
            },
        });
        return { code, messages: prompts.messages };
    }

    const docsLink = "https://docs.cortexkit.io/magic-context/help/compatibility/#omp-hide-secrets";

    it("warns with a docs link when Hide Secrets is on, without failing", async () => {
        const { code, messages } = await runWithUserConfig(
            "secrets:\n  enabled: true\ncompaction:\n  enabled: false\n",
        );

        const warning = messages.find((message) => message.includes("Hide Secrets"));
        expect(code).toBe(0);
        expect(warning).toStartWith("warn:WARN OMP Hide Secrets (secrets.enabled) is on");
        expect(warning).toContain(docsLink);
        expect(warning).toContain("CLI flags and live settings toggles can't be detected");
        expect(messages.join("\n")).not.toContain("sk-fixture-SECRET");
    });

    it("passes when Hide Secrets is off", async () => {
        const { messages } = await runWithUserConfig("secrets:\n  enabled: false\n");

        expect(messages).toContain(
            "success:PASS OMP Hide Secrets (secrets.enabled) is off in OMP settings files (CLI flags and live settings toggles can't be detected)",
        );
        expect(messages.some((message) => message.startsWith("warn:WARN OMP Hide"))).toBe(false);
    });

    it("passes when OMP has no settings file", async () => {
        const { messages } = await runWithUserConfig(undefined);

        expect(
            messages.some((message) =>
                message.startsWith(
                    "success:PASS OMP Hide Secrets (secrets.enabled) is not set in OMP settings files",
                ),
            ),
        ).toBe(true);
    });

    it("warns when the OMP settings file cannot be read", async () => {
        const { code, messages } = await runWithUserConfig({ directory: true });

        const warning = messages.find((message) => message.includes("Hide Secrets"));
        expect(code).toBe(0);
        expect(warning).toStartWith("warn:WARN Could not check OMP Hide Secrets (secrets.enabled)");
        expect(warning).toContain(docsLink);
    });
});
