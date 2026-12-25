import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import {
    chmodSync,
    existsSync,
    mkdirSync,
    readFileSync,
    rmSync,
    statSync,
    writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import {
    AntigravityAdapter,
    detectAntigravityBinary,
    resolveBundledAntigravityPluginSource,
} from "./antigravity";
import { getAdapter } from "./index";
import { HARNESS_NAMES, isHarnessKind } from "./types";

const ENV_KEYS = [
    "ANTIGRAVITY_CONFIG_DIR",
    "AGY_BIN",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "MAGIC_CONTEXT_STORAGE_DIR",
    "MAGIC_CONTEXT_LOG_PATH",
    "ANTIGRAVITY_PLUGIN_SOURCE_DIR",
    "HOME",
    "PATH",
] as const;

const originalEnv = new Map<string, string | undefined>();
const tempRoots: string[] = [];

beforeEach(() => {
    for (const key of ENV_KEYS) {
        if (!originalEnv.has(key)) originalEnv.set(key, process.env[key]);
    }
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-antigravity-adapter-"));
    tempRoots.push(root);
    const emptyBin = join(root, "empty-bin");
    mkdirSync(emptyBin, { recursive: true });
    mkdirSync(join(root, "home"), { recursive: true });
    mkdirSync(join(root, "xdg-config"), { recursive: true });
    mkdirSync(join(root, "xdg-data"), { recursive: true });
    mkdirSync(join(root, "agy-config"), { recursive: true });

    process.env.HOME = join(root, "home");
    process.env.PATH = emptyBin;
    process.env.XDG_CONFIG_HOME = join(root, "xdg-config");
    process.env.XDG_DATA_HOME = join(root, "xdg-data");
    process.env.ANTIGRAVITY_CONFIG_DIR = join(root, "agy-config");
    delete process.env.AGY_BIN;
    delete process.env.MAGIC_CONTEXT_STORAGE_DIR;
    delete process.env.MAGIC_CONTEXT_LOG_PATH;
    delete process.env.ANTIGRAVITY_PLUGIN_SOURCE_DIR;
});

afterEach(() => {
    for (const key of ENV_KEYS) {
        const value = originalEnv.get(key);
        if (value === undefined) delete process.env[key];
        else process.env[key] = value;
    }
    originalEnv.clear();
    for (const root of tempRoots.splice(0)) rmSync(root, { recursive: true, force: true });
});

function currentRoot(): string {
    const root = tempRoots.at(-1);
    if (!root) throw new Error("missing temp root");
    return root;
}

function createFixtureBundle(root: string, version = "9.9.9"): string {
    const dir = join(root, "fixture-bundle");
    mkdirSync(join(dir, "dist"), { recursive: true });
    mkdirSync(join(dir, "scripts"), { recursive: true });
    writeFileSync(
        join(dir, "plugin.json"),
        JSON.stringify({ name: "magic-context", version }, null, 2),
    );
    writeFileSync(join(dir, "hooks.json"), "{}");
    writeFileSync(join(dir, "mcp_config.json"), "{}");
    writeFileSync(join(dir, "dist", "mcp-server.js"), "// mcp server\n");
    writeFileSync(join(dir, "dist", "hook-runner.js"), "// hook runner\n");
    writeFileSync(join(dir, "scripts", "run-hook.sh"), "#!/usr/bin/env bash\nexit 0\n");
    writeFileSync(join(dir, "scripts", "run-mcp.sh"), "#!/usr/bin/env bash\nexit 0\n");
    chmodSync(join(dir, "scripts", "run-hook.sh"), 0o755);
    chmodSync(join(dir, "scripts", "run-mcp.sh"), 0o755);
    return dir;
}

describe("AntigravityAdapter", () => {
    it("registers antigravity as a first-class harness kind", () => {
        expect(isHarnessKind("antigravity")).toBe(true);
        expect(HARNESS_NAMES.antigravity).toBe("Antigravity");
        const adapter = getAdapter("antigravity");
        expect(adapter).toBeInstanceOf(AntigravityAdapter);
        expect(adapter.kind).toBe("antigravity");
        expect(adapter.displayName).toBe("Antigravity");
        expect(adapter.pluginPackageName).toBe("@cortexkit/antigravity-magic-context");
    });

    it("resolves isolated Antigravity and Magic Context config paths", () => {
        const adapter = new AntigravityAdapter();
        const root = currentRoot();
        const configDir = join(root, "agy-config");
        const pluginDir = join(configDir, "plugins", "magic-context");
        expect(adapter.hasPluginEntry()).toBe(false);
        expect(adapter.isInstalled()).toBe(true);
        expect(adapter.getConfigPaths()).toEqual({
            configDir,
            pluginConfigPath: join(pluginDir, "plugin.json"),
            magicContextConfigPath: join(root, "xdg-config", "cortexkit", "magic-context.jsonc"),
            secondaryConfigPath: join(pluginDir, "hooks.json"),
        });
    });

    it("installs from a fixture bundle, preserves script permissions, updates cleanly, and reads version", async () => {
        const root = currentRoot();
        const fixture = createFixtureBundle(root, "9.9.9");
        const adapter = new AntigravityAdapter({ pluginSourceDir: fixture });

        const first = await adapter.ensurePluginEntry();
        expect(first.ok).toBe(true);
        expect(first.action).toBe("added");
        const paths = adapter.getConfigPaths();
        expect(first.configPath).toBe(paths.pluginConfigPath);
        expect(adapter.hasPluginEntry()).toBe(true);
        expect(adapter.getInstalledPluginVersion()).toBe("9.9.9");

        const pluginDir = join(root, "agy-config", "plugins", "magic-context");
        expect(existsSync(join(pluginDir, "hooks.json"))).toBe(true);
        expect(existsSync(join(pluginDir, "mcp_config.json"))).toBe(true);
        expect(existsSync(join(pluginDir, "dist", "mcp-server.js"))).toBe(true);
        expect(existsSync(join(pluginDir, "dist", "hook-runner.js"))).toBe(true);
        for (const script of ["run-hook.sh", "run-mcp.sh"]) {
            const mode = statSync(join(pluginDir, "scripts", script)).mode & 0o777;
            expect(mode & 0o111).not.toBe(0);
            expect(mode).toBe(0o755);
        }

        // A stale file must disappear on update while the new version replaces plugin.json.
        writeFileSync(join(pluginDir, "stale.txt"), "old");
        writeFileSync(
            join(fixture, "plugin.json"),
            JSON.stringify({ name: "magic-context", version: "10.0.0" }, null, 2),
        );
        const second = await adapter.ensurePluginEntry();
        expect(second.ok).toBe(true);
        expect(second.action).toBe("updated");
        expect(existsSync(join(pluginDir, "stale.txt"))).toBe(false);
        expect(adapter.getInstalledPluginVersion()).toBe("10.0.0");
    });

    it("returns an error result when the plugin bundle is missing", async () => {
        const adapter = new AntigravityAdapter({
            pluginSourceDir: join(currentRoot(), "does-not-exist"),
        });
        const result = await adapter.ensurePluginEntry();
        expect(result.ok).toBe(false);
        expect(result.action).toBe("error");
        expect(adapter.hasPluginEntry()).toBe(false);
    });

    it("removes an installed plugin and treats a repeat removal as already absent", async () => {
        const root = currentRoot();
        const adapter = new AntigravityAdapter({
            pluginSourceDir: createFixtureBundle(root),
        });
        await adapter.ensurePluginEntry();

        const removed = await adapter.removePluginEntry();
        expect(removed.ok).toBe(true);
        expect(removed.action).toBe("updated");
        expect(adapter.hasPluginEntry()).toBe(false);

        const again = await adapter.removePluginEntry();
        expect(again.ok).toBe(true);
        expect(again.action).toBe("already_present");
    });

    it("reports harness log path and empty plugin cache info", () => {
        const adapter = new AntigravityAdapter();
        expect(adapter.getLogPath()).toBe(
            join(tmpdir(), "antigravity", "magic-context", "magic-context.log"),
        );
        expect(adapter.getPluginCacheInfo()).toEqual([{ path: null, exists: false, sizeBytes: 0 }]);
    });

    it("detects AGY_BIN override and PATH lookup", () => {
        const root = currentRoot();
        const binDir = join(root, "custom-bin");
        mkdirSync(binDir, { recursive: true });
        const agy = join(binDir, "agy");
        writeFileSync(agy, "#!/usr/bin/env bash\nexit 0\n");
        chmodSync(agy, 0o755);

        expect(detectAntigravityBinary()).toBeNull();
        process.env.AGY_BIN = agy;
        expect(detectAntigravityBinary()).toBe(agy);
        delete process.env.AGY_BIN;
        process.env.PATH = `${binDir}:${process.env.PATH ?? ""}`;
        expect(detectAntigravityBinary()).toBe(agy);
    });

    it("resolves a fixture source through ANTIGRAVITY_PLUGIN_SOURCE_DIR", () => {
        const fixture = createFixtureBundle(currentRoot());
        process.env.ANTIGRAVITY_PLUGIN_SOURCE_DIR = fixture;
        expect(resolveBundledAntigravityPluginSource()).toBe(fixture);
        expect(readFileSync(join(fixture, "plugin.json"), "utf-8")).toContain("magic-context");
    });
});
