import { afterAll, expect, test } from "bun:test";
import {
    chmodSync,
    mkdirSync,
    readFileSync,
    realpathSync,
    rmSync,
    symlinkSync,
    writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";

const root = createTestTempDirFromPath(join(tmpdir(), "doctor-opencode-fresh-"));
const cli = resolve(import.meta.dir, "../index.ts");
afterAll(() => rmSync(root, { recursive: true, force: true }));

async function doctor(
    name: string,
    config: string,
    version = "1.18.31",
    options: {
        jsonc?: string;
        args?: string[];
        cached?: string;
        ownership?: "moving" | "new_plugin";
        command?: "setup" | "doctor";
    } = {},
) {
    const home = join(root, name);
    const bin = join(home, "bin");
    const configDir = join(home, "config");
    // Doctor reads historian dumps and plugin logs under the temp directory.
    // A temp directory inside this test's root keeps it away from files other
    // tests or earlier runs left in the machine's temp directory.
    const tempDir = join(home, "tmp");
    mkdirSync(bin, { recursive: true });
    mkdirSync(tempDir, { recursive: true });
    mkdirSync(join(configDir, "opencode"), { recursive: true });
    const jsonPath = join(configDir, "opencode", "opencode.json");
    const jsoncPath = join(configDir, "opencode", "opencode.jsonc");
    writeFileSync(jsonPath, config);
    if (options.jsonc !== undefined) writeFileSync(jsoncPath, options.jsonc);
    if (options.ownership) {
        const records = join(home, "data", "cortexkit", "setup", "own-apps");
        mkdirSync(records, { recursive: true });
        const now = Date.now();
        writeFileSync(
            join(records, "opencode2.json"),
            JSON.stringify({
                schema: "ck.own-app/v1",
                app: "opencode2",
                state: options.ownership,
                parts: ["magic-context"],
                config_dirs: [join(configDir, "opencode")],
                since_ms: now,
                ...(options.ownership === "moving" && { until_ms: now + 60_000 }),
            }),
        );
    }
    if (options.cached !== undefined) {
        const plugin = "@cortexkit/opencode-magic-context";
        const packageDir = join(
            home,
            "cache/opencode/packages",
            `${plugin}@latest`,
            "node_modules",
            plugin,
        );
        mkdirSync(packageDir, { recursive: true });
        writeFileSync(
            join(packageDir, "package.json"),
            JSON.stringify({ name: plugin, version: options.cached }),
        );
    }
    // Only installation discovery needs this executable; no host or provider starts.
    writeFileSync(join(bin, "opencode"), `#!/bin/sh\necho ${version}\n`, { mode: 0o755 });
    const args = options.args ?? ["--force"];
    const child = Bun.spawn(
        [process.execPath, cli, options.command ?? "doctor", "--harness", "opencode", ...args],
        {
            windowsHide: true,
            env: {
                PATH: `${bin}:${process.env.PATH}`,
                HOME: home,
                XDG_CONFIG_HOME: configDir,
                XDG_DATA_HOME: join(home, "data"),
                XDG_STATE_HOME: join(home, "state"),
                XDG_RUNTIME_DIR: join(home, "runtime"),
                XDG_CACHE_HOME: join(home, "cache"),
                MAGIC_CONTEXT_STORAGE_DIR: join(home, "mc"),
                TMPDIR: tempDir,
                TMP: tempDir,
                TEMP: tempDir,
                // Doctor asks the npm registry for the latest version. Point it at a closed
                // local port so the lookup fails at once: on a busy runner the real
                // registry round trip pushed this spawn past the test timeout.
                npm_config_registry: "http://127.0.0.1:9",
            },
            cwd: home,
            stdout: "pipe",
            stderr: "pipe",
        },
    );
    const [stdout, stderr, exitCode] = await Promise.all([
        new Response(child.stdout).text(),
        new Response(child.stderr).text(),
        child.exited,
    ]);
    return {
        output: stdout + stderr,
        exitCode,
        home,
        jsonPath,
        jsoncPath,
        json: readFileSync(jsonPath, "utf-8"),
        jsonc: options.jsonc === undefined ? null : readFileSync(jsoncPath, "utf-8"),
    };
}

test("fresh unregistered OpenCode needs neither registration nor a first-session database", async () => {
    const result = await doctor("unregistered", "{}");
    expect(result.output).toContain("Magic Context is not installed there (run setup to add it)");
    expect(result.output).toContain("OpenCode session database not yet created");
    expect(result.output).not.toContain("FAIL OpenCode session database");
    expect(result.output).not.toContain("need manual attention");
    expect(result.exitCode).toBe(0);
});

test.each([
    "doctor",
    "setup",
] as const)("OpenCode 2 %s leaves a Setup-owned plugin entry absent", async (command) => {
    const state = command === "doctor" ? "new_plugin" : "moving";
    const result = await doctor(`own-app-${command}`, "{}", "2.0.22", {
        command,
        ownership: state,
        args: command === "doctor" ? ["--fix"] : [],
    });
    expect(result.exitCode).toBe(0);
    expect(result.json).toBe("{}");
    expect(result.output.match(/OpenCode 2 CortexKit Setup state:/g)).toHaveLength(1);
    expect(result.output).toContain(`CortexKit Setup state: ${state}`);
    expect(result.output).not.toContain("Magic Context is not installed there");
});

test("OpenCode 1 doctor still reports the missing plugin in a config folder used by OpenCode 2", async () => {
    const result = await doctor("own-app-opencode1", "{}", "1.18.31", { ownership: "new_plugin" });
    expect(result.output).not.toContain("CortexKit Setup state:");
    expect(result.output).toContain("Magic Context is not installed there");
});

test("registered OpenCode still fails for a missing session database", async () => {
    const result = await doctor(
        "registered",
        JSON.stringify({ plugin: ["@cortexkit/opencode-magic-context"] }),
    );
    expect(result.output).toContain("FAIL OpenCode session database");
    expect(result.output).not.toContain("OpenCode session database not yet created");
});

test("unreadable OpenCode registration still exposes a missing session database", async () => {
    const result = await doctor("unreadable", "{broken");
    expect(result.output).toContain("FAIL OpenCode session database");
    expect(result.output).not.toContain("OpenCode session database not yet created");
});

test("doctor warns about an old store that has not reached the shared location", async () => {
    const oldStore = join(root, "old-store/data/opencode/storage/plugin/magic-context/context.db");
    mkdirSync(dirname(oldStore), { recursive: true });
    writeFileSync(oldStore, "old data");
    const { output } = await doctor("old-store", "{}");
    expect(output).toContain(`is still in ${oldStore}`);
    expect(output).toContain("The next start of the plugin copies it");
    expect(output).not.toContain("Shared context DB not yet created");
});

test.skipIf(process.platform === "win32")(
    "doctor says that a linked data folder shared with other files stays open",
    async () => {
        const home = join(root, "linked-store");
        const shared = join(home, "shared");
        mkdirSync(shared, { recursive: true });
        writeFileSync(join(shared, "notes.txt"), "not ours");
        chmodSync(shared, 0o755);
        symlinkSync(shared, join(home, "mc"));
        const { output } = await doctor("linked-store", "{}", undefined, { args: [] });
        expect(output).toContain(
            `Other accounts on this computer can still open the folder ${realpathSync(shared)} and see the file names in it, because it holds 1 entry that Magic Context did not create; to close it, move Magic Context's data to a folder of its own.`,
        );

        chmodSync(shared, 0o700);
        const closed = await doctor("linked-store", "{}", undefined, { args: [] });
        expect(closed.output).not.toContain("Other accounts on this computer");
    },
);

const DCP_CONFLICT =
    "Conflict: opencode-dcp plugin is installed — it conflicts with Magic Context's context management";

test("doctor reports a DCP string under plugins on OpenCode 2 but not OpenCode 1", async () => {
    const config = JSON.stringify({
        plugin: ["@cortexkit/opencode-magic-context"],
        plugins: ["@tarquinen/opencode-dcp@latest"],
    });
    const v2 = await doctor("dcp-string-v2", config, "2.0.22");
    expect(v2.output).toContain(DCP_CONFLICT);
    const v1 = await doctor("dcp-string-v1", config);
    expect(v1.output).toContain("No conflicts detected (compaction, DCP, OMO hooks)");
    expect(v1.output).not.toContain(DCP_CONFLICT);
});

test("doctor reports the same DCP conflict for a plugins object and a legacy plugin entry", async () => {
    const magicContext = "@cortexkit/opencode-magic-context";
    const dcp = "@tarquinen/opencode-dcp@latest";
    const plural = await doctor(
        "dcp-object-v2",
        JSON.stringify({ plugin: [magicContext], plugins: [{ package: dcp }] }),
        "2.0.22",
    );
    expect(plural.output).toContain(DCP_CONFLICT);
    const legacy = await doctor(
        "dcp-legacy-v2",
        JSON.stringify({ plugin: [magicContext, dcp] }),
        "2.0.22",
    );
    expect(legacy.output).toContain(DCP_CONFLICT);
});

const PLUGIN = "@cortexkit/opencode-magic-context";
const NO_COMPACTION = '"compaction": { "auto": false, "prune": false }';

test("doctor finds an entry in opencode.json next to an opencode.jsonc without one", async () => {
    const json = `{ "plugin": ["${PLUGIN}@latest"] }`;
    const jsonc = `{\n  // mine\n  ${NO_COMPACTION}\n}\n`;
    const result = await doctor("json-entry", json, undefined, {
        jsonc,
        args: [],
        cached: "0.1.0",
    });
    expect(result.output).toContain("Plugin registered in opencode.json\n");
    expect(result.output).toContain(`OpenCode config: ${result.jsonPath}, ${result.jsoncPath}`);
    expect(result.output).not.toContain("is not installed there");
    // The cached copy is the one the opencode.json entry loads.
    expect(result.output).toContain("Plugin cache version check unavailable");
    expect(result.output).not.toContain("unused cached copy");
    expect([result.json, result.jsonc]).toEqual([json, jsonc]);
});

test("the issue report sees an entry in opencode.json next to an opencode.jsonc", async () => {
    const result = await doctor(
        "json-entry-report",
        `{ "plugin": ["${PLUGIN}@latest"] }`,
        undefined,
        {
            jsonc: "{}",
            args: ["--issue", "--report", "report.md"],
        },
    );
    expect(readFileSync(join(result.home, "report.md"), "utf-8")).toContain(
        "Plugin registered in opencode config: true",
    );
});

test("doctor --force upgrades the entry in the file that holds it", async () => {
    const jsonc = `{ ${NO_COMPACTION} }`;
    const result = await doctor(
        "json-entry-force",
        `{ "plugin": ["${PLUGIN}@0.42.6"] }`,
        undefined,
        {
            jsonc,
        },
    );
    expect(JSON.parse(result.json)).toEqual({ plugin: [`${PLUGIN}@latest`] });
    expect(result.jsonc).toBe(jsonc);
});

test("doctor names both files holding an entry, and --fix keeps the one in opencode.jsonc", async () => {
    const json = `{ "plugin": ["other", "${PLUGIN}@latest"] }`;
    const jsonc = `{\n  // mine\n  "plugin": ["${PLUGIN}@latest"],\n  ${NO_COMPACTION}\n}\n`;
    const plain = await doctor("both-plain", json, undefined, { jsonc, args: [] });
    expect(plain.output).toContain(
        "Magic Context is registered 2 times in opencode.json and opencode.jsonc",
    );
    expect([plain.json, plain.jsonc]).toEqual([json, jsonc]);

    const fixed = await doctor("both-fix", json, undefined, { jsonc, args: ["--fix"] });
    expect(fixed.output).toContain(
        `Removed 1 duplicate Magic Context entry from opencode.json; kept ${PLUGIN}@latest under "plugin" in opencode.jsonc`,
    );
    expect([fixed.json, fixed.jsonc]).toEqual(['{ "plugin": ["other"] }', jsonc]);
});

test("doctor turns compaction off in opencode.json when that is where it is on", async () => {
    const jsonc = `{ "plugin": ["${PLUGIN}@latest"] }`;
    const result = await doctor(
        "json-compaction",
        '{ "compaction": { "auto": true, "prune": false } }',
        undefined,
        { jsonc, args: [] },
    );
    expect(result.output).toContain(`Fixed: Disabled auto-compaction in ${result.jsonPath}`);
    expect(result.json).toBe('{ "compaction": { "auto": false, "prune": false } }');
    expect(result.jsonc).toBe(jsonc);
});

test("an unparseable opencode.json stops every change to opencode.jsonc and is named", async () => {
    const jsonc = `{ "plugin": ["${PLUGIN}@0.42.6"], "compaction": { "auto": true } }`;
    const result = await doctor("broken-json", "{broken", undefined, {
        jsonc,
        args: ["--force", "--fix"],
    });
    expect(result.output).toContain("Plugin registered in opencode.jsonc");
    expect(result.output).toContain(`Could not read ${result.jsonPath}`);
    expect(result.output).toContain("OpenCode settings were not changed");
    expect([result.json, result.jsonc]).toEqual(["{broken", jsonc]);
});
