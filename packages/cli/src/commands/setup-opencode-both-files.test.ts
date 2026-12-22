import { afterEach, expect, spyOn, test } from "bun:test";
import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import * as opencodeDetect from "../lib/opencode-detect";
import * as prompts from "../lib/prompts";
import { runSetup } from "./setup-opencode";

const PLUGIN = "@cortexkit/opencode-magic-context@latest";
const restores: Array<() => void> = [];

afterEach(() => {
    for (const restore of restores.splice(0).reverse()) restore();
});

/** Runs the whole setup wizard over a throwaway config folder; no OpenCode is started. */
async function setup(json: string, jsonc: string, dryRun = false) {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-setup-both-"));
    restores.push(() => rmSync(root, { recursive: true, force: true }));
    const configDir = join(root, "config", "opencode");
    const env: Record<string, string | undefined> = {
        HOME: root,
        XDG_CONFIG_HOME: join(root, "config"),
        XDG_DATA_HOME: join(root, "data"),
        OPENCODE_CONFIG_DIR: configDir,
        OPENCODE_CONFIG: undefined,
        OPENCODE_DISABLE_AUTOCOMPACT: undefined,
    };
    const saved = Object.fromEntries(Object.keys(env).map((key) => [key, process.env[key]]));
    const apply = (values: Record<string, string | undefined>) => {
        for (const [key, value] of Object.entries(values)) {
            if (value === undefined) delete process.env[key];
            else process.env[key] = value;
        }
    };
    apply(env);
    restores.push(() => apply(saved));
    const project = join(root, "project");
    mkdirSync(project, { recursive: true });
    const cwd = process.cwd();
    process.chdir(project);
    restores.push(() => process.chdir(cwd));

    mkdirSync(configDir, { recursive: true });
    const jsonPath = join(configDir, "opencode.json");
    const jsoncPath = join(configDir, "opencode.jsonc");
    writeFileSync(jsonPath, json);
    writeFileSync(jsoncPath, jsonc);

    const output: string[] = [];
    const record = (message: string) => void output.push(message);
    const originalText = prompts.promptIO.text;
    prompts.promptIO.text = async () => "a/historian";
    restores.push(() => {
        prompts.promptIO.text = originalText;
    });
    for (const spy of [
        spyOn(opencodeDetect, "detectOpenCode").mockReturnValue({ kind: "none" }),
        spyOn(prompts, "confirm").mockImplementation(
            async (message) => !/dreamer|Star the repo/.test(message),
        ),
        spyOn(prompts.log, "success").mockImplementation(record),
        spyOn(prompts.log, "info").mockImplementation(record),
        spyOn(prompts.log, "warn").mockImplementation(record),
        spyOn(prompts.log, "error").mockImplementation(record),
        spyOn(prompts.log, "message").mockImplementation(record),
    ]) {
        restores.push(() => spy.mockRestore());
    }

    const code = await runSetup(dryRun);
    return {
        code,
        output,
        jsonPath,
        jsoncPath,
        json: readFileSync(jsonPath, "utf-8"),
        jsonc: readFileSync(jsoncPath, "utf-8"),
    };
}

test("setup changes only opencode.json when it holds the entry and the compaction setting", async () => {
    const jsonc = '{ "model": "a/b" } // mine\n';
    const result = await setup(
        `{ "plugin": ["${PLUGIN}"], "compaction": { "auto": true, "prune": false } }`,
        jsonc,
    );
    expect(result.code).toBe(0);
    expect(result.output).toContain(`Plugin added to ${result.jsonPath}`);
    expect(result.json).toBe(
        `{ "plugin": ["${PLUGIN}"], "compaction": { "auto": false, "prune": false } }`,
    );
    expect(result.jsonc).toBe(jsonc);
});

test("setup reports the duplicate it removed from opencode.json", async () => {
    const result = await setup(`{ "plugin": ["${PLUGIN}"] }`, `{ "plugin": ["${PLUGIN}"] }`);
    expect(result.code).toBe(0);
    expect(result.output).toContain(`Plugin added to ${result.jsoncPath}`);
    expect(result.output).toContain(`Removed the duplicate plugin entry from ${result.jsonPath}`);
    expect(result.json).toBe('{ "plugin": [] }');
});

test("setup offers to remove opencode-dcp found only in opencode.json", async () => {
    const result = await setup('{ "plugin": ["@tarquinen/opencode-dcp@latest"] }', "{}");
    expect(result.output).toContain("Found conflicting plugin: @tarquinen/opencode-dcp@latest");
    expect(result.json).toBe('{ "plugin": [] }');
});

test("setup stops before any write when opencode.json cannot be parsed", async () => {
    const result = await setup("{broken", `{ "plugin": [] }`);
    expect(result.code).toBe(1);
    expect(result.output.join("\n")).toContain(`unparseable config ${result.jsonPath}`);
    expect([result.json, result.jsonc]).toEqual(["{broken", '{ "plugin": [] }']);
});

test("a dry run names the file that holds the entry", async () => {
    const result = await setup(`{ "plugin": ["${PLUGIN}"] }`, "{}", true);
    expect(result.output.join("\n")).toContain(`would keep the plugin entry in ${result.jsonPath}`);
});
