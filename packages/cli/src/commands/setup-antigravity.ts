import { existsSync, mkdirSync, readFileSync } from "node:fs";
import { dirname } from "node:path";
import { stringify as stringifyJsonc } from "comment-json";
import { AntigravityAdapter } from "../adapters/antigravity";
import { writeFileAtomic } from "../lib/atomic-write";
import { parseJsoncPreservingComments } from "../lib/jsonc-config";
import { getAntigravityMagicContextPluginDir } from "../lib/paths";
import { log } from "../lib/prompts";

export const DEFAULT_ANTIGRAVITY_MODEL = "gemini-4-carbon-low";

export interface RunAntigravitySetupOptions {
    dryRun?: boolean;
    sourceDir?: string;
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
    return value !== null && typeof value === "object" && !Array.isArray(value);
}

function ensureChildObject(parent: Record<string, unknown>, key: string): Record<string, unknown> {
    const existing = parent[key];
    if (isPlainRecord(existing)) return existing;
    const created: Record<string, unknown> = {};
    parent[key] = created;
    return created;
}

function ensureAntigravityModelBlock(
    parent: Record<string, unknown>,
    defaultModel: string,
): boolean {
    const existing = parent.antigravity;
    if (isPlainRecord(existing)) {
        const currentModel = existing.model;
        if (typeof currentModel === "string" && currentModel.trim().length > 0) {
            return false;
        }
        if (
            currentModel === undefined ||
            currentModel === null ||
            typeof currentModel === "string"
        ) {
            existing.model = defaultModel;
            return true;
        }
        return false;
    }
    parent.antigravity = { model: defaultModel };
    return true;
}

export async function runSetup(options: RunAntigravitySetupOptions = {}): Promise<number> {
    const dryRun = options.dryRun === true;
    const adapter = new AntigravityAdapter(
        options.sourceDir ? { pluginSourceDir: options.sourceDir } : {},
    );
    const paths = adapter.getConfigPaths();
    const pluginDir = getAntigravityMagicContextPluginDir();

    try {
        if (dryRun) {
            const action = adapter.hasPluginEntry() ? "update" : "install";
            log.info(`[dry-run] would ${action} Antigravity plugin at ${pluginDir}.`);
        } else {
            const result = await adapter.ensurePluginEntry();
            if (!result.ok) {
                log.error(result.message);
                return 1;
            }
            log.success(result.message);
        }

        const configPath = paths.magicContextConfigPath;
        const config = existsSync(configPath)
            ? parseJsoncPreservingComments(readFileSync(configPath, "utf-8"))
            : {};
        let changed = false;

        const historian = ensureChildObject(config, "historian");
        if (ensureAntigravityModelBlock(historian, DEFAULT_ANTIGRAVITY_MODEL)) {
            changed = true;
        }
        const dreamer = ensureChildObject(config, "dreamer");
        if (ensureAntigravityModelBlock(dreamer, DEFAULT_ANTIGRAVITY_MODEL)) {
            changed = true;
        }

        if (changed) {
            if (dryRun) {
                log.info(
                    `[dry-run] would add historian.antigravity and dreamer.antigravity blocks to ${configPath}.`,
                );
            } else {
                mkdirSync(dirname(configPath), { recursive: true });
                writeFileAtomic(configPath, `${stringifyJsonc(config, null, 2)}\n`, {
                    ownerOnly: true,
                });
                log.success(`Updated Antigravity config blocks in ${configPath}.`);
            }
        } else {
            log.info(`Antigravity config blocks already present in ${configPath}.`);
        }
    } catch (error) {
        log.error(error instanceof Error ? error.message : String(error));
        return 1;
    }

    return 0;
}
