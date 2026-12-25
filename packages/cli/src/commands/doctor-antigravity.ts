import { existsSync } from "node:fs";
import { isAbsolute, join } from "node:path";
import { getMagicContextStorageDir } from "@magic-context/core/shared/data-path";
import {
    AntigravityAdapter,
    detectAntigravityBinary,
    resolveBundledAntigravityPluginSource,
} from "../adapters/antigravity";
import { writeFileAtomic } from "../lib/atomic-write";
import { getPersistedSchemaVersion, openExistingContextDatabase } from "../lib/database-access";
import { IssuePrivacy } from "../lib/issue-privacy";
import { readJsoncConfig } from "../lib/jsonc-config";
import { getAntigravityConfigDir, getAntigravityMagicContextPluginDir } from "../lib/paths";
import { log } from "../lib/prompts";

type Status = "pass" | "warn" | "fail" | "info";

interface CheckResult {
    status: Status;
    message: string;
}

interface Evaluation {
    results: CheckResult[];
    pluginIncomplete: boolean;
}

export interface RunAntigravityDoctorOptions {
    fix?: boolean;
    force?: boolean;
    issue?: boolean;
    report?: string;
    cwd?: string;
    pluginSourceDir?: string;
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
    return value !== null && typeof value === "object" && !Array.isArray(value);
}

function antigravityBlockStatus(
    config: Record<string, unknown>,
    agent: "historian" | "dreamer",
): { ok: boolean; message: string } {
    const section = config[agent];
    if (!isPlainRecord(section)) {
        return { ok: false, message: `Missing ${agent}.antigravity block` };
    }
    const block = section.antigravity;
    if (!isPlainRecord(block)) {
        return { ok: false, message: `Missing ${agent}.antigravity block` };
    }
    const model = block.model;
    const hasModel =
        (typeof model === "string" && model.trim().length > 0) ||
        (isPlainRecord(model) && typeof model.model === "string" && model.model.trim().length > 0);
    const fallback = block.fallback_models;
    const hasFallback = Array.isArray(fallback) && fallback.length > 0;
    if (hasModel || hasFallback) {
        return { ok: true, message: `${agent}.antigravity configured` };
    }
    return { ok: false, message: `${agent}.antigravity block has no model configured` };
}

function evaluate(adapter: AntigravityAdapter): Evaluation {
    const results: CheckResult[] = [];
    let pluginIncomplete = false;

    // (a) agy binary / config dir presence
    const binary = detectAntigravityBinary();
    const configDir = getAntigravityConfigDir();
    const configDirExists = existsSync(configDir);
    if (binary) {
        results.push({ status: "pass", message: `Antigravity CLI (agy) detected at ${binary}` });
    } else if (configDirExists) {
        results.push({
            status: "warn",
            message: `Antigravity CLI (agy) not found on PATH; config directory exists at ${configDir}`,
        });
    } else {
        results.push({
            status: "fail",
            message: `Antigravity CLI (agy) not found and no config directory at ${configDir}. ${adapter.getInstallHint()}`,
        });
    }
    if (configDirExists) {
        results.push({
            status: "pass",
            message: `Antigravity config directory found at ${configDir}`,
        });
    } else {
        results.push({
            status: "info",
            message: `Antigravity config directory not created yet at ${configDir}`,
        });
    }

    // (b) plugin directory + required files
    const pluginDir = getAntigravityMagicContextPluginDir();
    const requiredFiles = [
        "plugin.json",
        "hooks.json",
        "mcp_config.json",
        join("dist", "mcp-server.js"),
        join("dist", "hook-runner.js"),
    ];
    if (!existsSync(pluginDir)) {
        pluginIncomplete = true;
        results.push({
            status: "fail",
            message: `Magic Context plugin directory not found at ${pluginDir}`,
        });
    } else {
        const missing = requiredFiles.filter((file) => !existsSync(join(pluginDir, file)));
        if (missing.length > 0) {
            pluginIncomplete = true;
            for (const file of missing) {
                results.push({
                    status: "fail",
                    message: `Missing Antigravity plugin file: ${join(pluginDir, file)}`,
                });
            }
        } else {
            results.push({
                status: "pass",
                message: `Antigravity plugin files verified in ${pluginDir}`,
            });
        }
        const pluginJsonPath = join(pluginDir, "plugin.json");
        if (existsSync(pluginJsonPath)) {
            const version = adapter.getInstalledPluginVersion();
            if (version) {
                results.push({
                    status: "pass",
                    message: `Antigravity plugin version ${version} (${pluginJsonPath})`,
                });
            } else {
                pluginIncomplete = true;
                results.push({
                    status: "fail",
                    message: `Could not read version from ${pluginJsonPath}`,
                });
            }
        }
    }

    // (c) magic-context.jsonc historian.antigravity & dreamer.antigravity config
    const configPath = adapter.getConfigPaths().magicContextConfigPath;
    if (!existsSync(configPath)) {
        results.push({
            status: "fail",
            message: `Magic Context config not found at ${configPath}`,
        });
    } else {
        const parsed = readJsoncConfig(configPath);
        if (parsed.kind === "parse-error") {
            results.push({
                status: "fail",
                message: `Invalid Magic Context config at ${configPath}: ${parsed.error.message}`,
            });
        } else if (parsed.kind === "parsed") {
            const historian = antigravityBlockStatus(parsed.value, "historian");
            results.push({
                status: historian.ok ? "pass" : "fail",
                message: historian.ok
                    ? `${historian.message} in ${configPath}`
                    : `${historian.message} in ${configPath}`,
            });
            const dreamerSection = isPlainRecord(parsed.value.dreamer)
                ? parsed.value.dreamer
                : undefined;
            const dreamerDisabled = dreamerSection?.disable === true;
            const dreamer = antigravityBlockStatus(parsed.value, "dreamer");
            if (dreamerDisabled) {
                results.push({
                    status: "info",
                    message: `dreamer.antigravity check skipped (dreamer.disable=true) in ${configPath}`,
                });
            } else {
                results.push({
                    status: dreamer.ok ? "pass" : "fail",
                    message: `${dreamer.message} in ${configPath}`,
                });
            }
        } else {
            results.push({
                status: "fail",
                message: `Magic Context config disappeared at ${configPath}`,
            });
        }
    }

    // (d) shared context.db readability & schema version
    const dbPath = join(getMagicContextStorageDir(), "context.db");
    if (!existsSync(dbPath)) {
        results.push({
            status: "info",
            message: `Shared context DB not created yet at ${dbPath}`,
        });
    } else {
        let db: ReturnType<typeof openExistingContextDatabase> = null;
        try {
            db = openExistingContextDatabase(dbPath, { readonly: true });
            if (!db) {
                results.push({
                    status: "info",
                    message: `Shared context DB not found at ${dbPath}`,
                });
            } else {
                const version = getPersistedSchemaVersion(db);
                results.push({
                    status: "pass",
                    message: `Shared context DB readable at ${dbPath} (schema v${version})`,
                });
            }
        } catch (error) {
            results.push({
                status: "fail",
                message: `Shared context DB unreadable at ${dbPath}: ${
                    error instanceof Error ? error.message : String(error)
                }`,
            });
        } finally {
            db?.close();
        }
    }

    return { results, pluginIncomplete };
}

function writeDiagnosticReport(reportPath: string, cwd: string, results: CheckResult[]): void {
    const target = isAbsolute(reportPath) ? reportPath : join(cwd, reportPath);
    const privacy = new IssuePrivacy({ results }, [cwd]);
    const lines = [
        "## Antigravity diagnostics",
        ...results.map(
            (result) =>
                `- ${result.status.toUpperCase()}: ${privacy.healthMessage(result.message)}`,
        ),
        "",
    ];
    writeFileAtomic(target, lines.join("\n"));
    log.success(`Sanitized report written to ${target}`);
}

export async function runAntigravityDoctor(
    options: RunAntigravityDoctorOptions = {},
): Promise<number> {
    const adapter = new AntigravityAdapter(
        options.pluginSourceDir ? { pluginSourceDir: options.pluginSourceDir } : {},
    );
    let evaluation = evaluate(adapter);

    if (options.fix && evaluation.pluginIncomplete) {
        const source = options.pluginSourceDir ?? resolveBundledAntigravityPluginSource();
        if (source) {
            const result = await adapter.ensurePluginEntry();
            if (result.ok) {
                log.success(result.message);
            } else {
                log.error(result.message);
            }
            evaluation = evaluate(adapter);
        } else {
            log.warn("Cannot repair Antigravity plugin: bundled plugin source is unavailable.");
        }
    }

    for (const result of evaluation.results) {
        const line = `${result.status.toUpperCase()} ${result.message}`;
        if (result.status === "pass") log.success(line);
        else if (result.status === "info") log.info(line);
        else if (result.status === "warn") log.warn(line);
        else log.error(line);
    }

    const pass = evaluation.results.filter((r) => r.status === "pass").length;
    const warn = evaluation.results.filter((r) => r.status === "warn").length;
    const fail = evaluation.results.filter((r) => r.status === "fail").length;
    log.info(`Summary: PASS ${pass} / WARN ${warn} / FAIL ${fail}`);

    if (options.report) {
        writeDiagnosticReport(options.report, options.cwd ?? process.cwd(), evaluation.results);
    } else if (options.issue) {
        log.warn(
            "Interactive issue submission is not supported for Antigravity; pass --report <path>.",
        );
    }

    return fail === 0 ? 0 : 1;
}
