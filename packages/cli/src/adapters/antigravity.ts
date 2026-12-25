import {
    chmodSync,
    cpSync,
    existsSync,
    mkdirSync,
    readdirSync,
    readFileSync,
    rmSync,
    statSync,
} from "node:fs";
import { createRequire } from "node:module";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { resolveCortexKitUserConfigPath } from "@magic-context/core/config/migrate-config-location";
import { findOnPath, isExecutableFile } from "../lib/find-on-path";
import {
    envFirstHomeDir,
    getAntigravityConfigDir,
    getAntigravityMagicContextPluginDir,
    getMagicContextLogPath,
} from "../lib/paths";
import type {
    HarnessAdapter,
    HarnessConfigPaths,
    PluginCacheInfo,
    PluginEntryResult,
} from "./types";

const CURRENT_DIR = dirname(fileURLToPath(import.meta.url));

/**
 * Locate an executable `agy` binary from AGY_BIN, PATH, or common install dirs.
 */
export function detectAntigravityBinary(): string | null {
    const rawEnvBin = process.env.AGY_BIN?.trim();
    if (rawEnvBin) {
        const envBin = rawEnvBin.startsWith("~/")
            ? join(envFirstHomeDir(), rawEnvBin.slice(2))
            : rawEnvBin;
        if (isExecutableFile(envBin) || existsSync(envBin)) return envBin;
    }

    const fromPath = findOnPath("agy");
    if (fromPath) return fromPath;

    const home = envFirstHomeDir();
    const candidates =
        process.platform === "win32"
            ? [
                  join(home, ".local", "bin", "agy.exe"),
                  join(home, ".local", "bin", "agy.cmd"),
                  "C:\\Program Files\\Antigravity\\agy.exe",
              ]
            : [join(home, ".local", "bin", "agy"), "/opt/homebrew/bin/agy", "/usr/local/bin/agy"];
    for (const candidate of candidates) {
        if (isExecutableFile(candidate)) return candidate;
    }
    return null;
}

function hasPluginManifest(dir: string): boolean {
    return existsSync(join(dir, "plugin.json"));
}

/**
 * Locate the built Antigravity plugin bundle (`packages/antigravity-plugin/dist/plugin`)
 * relative to the CLI source tree, dist bundle, cwd, or installed node_modules.
 */
export function resolveBundledAntigravityPluginSource(): string | null {
    const candidates: string[] = [];

    const envSource = process.env.ANTIGRAVITY_PLUGIN_SOURCE_DIR?.trim();
    if (envSource) {
        candidates.push(isAbsolute(envSource) ? envSource : resolve(envSource));
    }

    // Workspace layout from source (packages/cli/src/adapters) and dist (packages/cli/dist).
    candidates.push(resolve(CURRENT_DIR, "../../../antigravity-plugin/dist/plugin"));
    candidates.push(resolve(CURRENT_DIR, "../../antigravity-plugin/dist/plugin"));
    candidates.push(resolve(CURRENT_DIR, "../antigravity-plugin/dist/plugin"));

    // Running from a workspace root or packages/cli.
    const cwd = process.cwd();
    candidates.push(resolve(cwd, "packages/antigravity-plugin/dist/plugin"));
    candidates.push(resolve(cwd, "../antigravity-plugin/dist/plugin"));

    // Installed package layouts (`node_modules/@cortexkit/antigravity-magic-context`).
    candidates.push(resolve(cwd, "node_modules/@cortexkit/antigravity-magic-context/dist/plugin"));
    candidates.push(resolve(cwd, "node_modules/@cortexkit/antigravity-magic-context/plugin"));

    const requireFromHere = createRequire(import.meta.url);
    for (const req of [requireFromHere, createRequire(join(cwd, "package.json"))]) {
        try {
            const pkgPath = req.resolve("@cortexkit/antigravity-magic-context/package.json");
            const pkgDir = dirname(pkgPath);
            candidates.push(join(pkgDir, "dist", "plugin"));
            candidates.push(join(pkgDir, "plugin"));
        } catch {
            // Package is not installed in node_modules.
        }
    }

    for (const candidate of candidates) {
        if (hasPluginManifest(candidate)) return resolve(candidate);
    }
    return null;
}

export interface AntigravityAdapterOptions {
    /** Override the plugin bundle source directory (primarily for tests). */
    pluginSourceDir?: string;
    /** Alias for `pluginSourceDir`. */
    sourceDir?: string;
}

export class AntigravityAdapter implements HarnessAdapter {
    readonly kind = "antigravity" as const;
    readonly displayName = "Antigravity";
    readonly pluginPackageName = "@cortexkit/antigravity-magic-context";
    private readonly pluginSourceDir?: string;

    constructor(options: AntigravityAdapterOptions = {}) {
        this.pluginSourceDir = options.pluginSourceDir ?? options.sourceDir;
    }

    isInstalled(): boolean {
        return detectAntigravityBinary() !== null || existsSync(getAntigravityConfigDir());
    }

    hasPluginEntry(): boolean {
        return existsSync(join(getAntigravityMagicContextPluginDir(), "plugin.json"));
    }

    getConfigPaths(): HarnessConfigPaths {
        const pluginDir = getAntigravityMagicContextPluginDir();
        return {
            configDir: getAntigravityConfigDir(),
            pluginConfigPath: join(pluginDir, "plugin.json"),
            magicContextConfigPath: resolveCortexKitUserConfigPath(),
            secondaryConfigPath: join(pluginDir, "hooks.json"),
        };
    }

    async ensurePluginEntry(): Promise<PluginEntryResult> {
        const targetDir = getAntigravityMagicContextPluginDir();
        const configPath = join(targetDir, "plugin.json");
        const sourceDir = this.pluginSourceDir ?? resolveBundledAntigravityPluginSource();
        if (!sourceDir) {
            return {
                ok: false,
                action: "error",
                message:
                    "Could not find the built Antigravity plugin bundle. Build packages/antigravity-plugin first.",
                configPath,
            };
        }
        if (!hasPluginManifest(sourceDir)) {
            return {
                ok: false,
                action: "error",
                message: `Antigravity plugin bundle at ${sourceDir} is missing plugin.json.`,
                configPath,
            };
        }

        const existed = existsSync(targetDir);
        try {
            rmSync(targetDir, { recursive: true, force: true });
            mkdirSync(dirname(targetDir), { recursive: true });
            cpSync(sourceDir, targetDir, {
                recursive: true,
                force: true,
                dereference: true,
            });
            preserveScriptPermissions(sourceDir, targetDir);
            return {
                ok: true,
                action: existed ? "updated" : "added",
                message: existed
                    ? `Updated Magic Context plugin in ${targetDir}.`
                    : `Installed Magic Context plugin into ${targetDir}.`,
                configPath,
            };
        } catch (error) {
            return {
                ok: false,
                action: "error",
                message: `Failed to install Antigravity plugin into ${targetDir}: ${
                    error instanceof Error ? error.message : String(error)
                }`,
                configPath,
            };
        }
    }

    async removePluginEntry(): Promise<PluginEntryResult> {
        const targetDir = getAntigravityMagicContextPluginDir();
        const configPath = join(targetDir, "plugin.json");
        if (!existsSync(targetDir)) {
            return {
                ok: true,
                action: "already_present",
                message: `Antigravity plugin is not installed at ${targetDir}.`,
                configPath,
            };
        }
        try {
            rmSync(targetDir, { recursive: true, force: true });
            return {
                ok: true,
                action: "updated",
                message: `Removed Magic Context plugin from ${targetDir}.`,
                configPath,
            };
        } catch (error) {
            return {
                ok: false,
                action: "error",
                message: `Failed to remove Antigravity plugin from ${targetDir}: ${
                    error instanceof Error ? error.message : String(error)
                }`,
                configPath,
            };
        }
    }

    getInstallHint(): string {
        return "Install Antigravity CLI (`agy`) and make sure it is available on PATH.";
    }

    getPluginCacheInfo(): PluginCacheInfo[] {
        return [{ path: null, exists: false, sizeBytes: 0 }];
    }

    getLogPath(): string {
        return getMagicContextLogPath("antigravity");
    }

    getInstalledPluginVersion(): string | null {
        const pluginJsonPath = this.getConfigPaths().pluginConfigPath;
        if (!existsSync(pluginJsonPath)) return null;
        try {
            const parsed = JSON.parse(readFileSync(pluginJsonPath, "utf-8")) as {
                version?: unknown;
            };
            return typeof parsed.version === "string" && parsed.version.trim().length > 0
                ? parsed.version.trim()
                : null;
        } catch {
            return null;
        }
    }
}

function preserveScriptPermissions(sourceDir: string, targetDir: string): void {
    const scriptsDir = join(targetDir, "scripts");
    if (!existsSync(scriptsDir)) return;
    for (const entry of readdirSync(scriptsDir)) {
        if (!entry.endsWith(".sh")) continue;
        const sourceFile = join(sourceDir, "scripts", entry);
        const targetFile = join(scriptsDir, entry);
        let mode = 0o755;
        try {
            mode = statSync(sourceFile).mode & 0o777;
        } catch {
            // Keep standard executable mode when the source stat is unavailable.
        }
        chmodSync(targetFile, mode);
    }
}
