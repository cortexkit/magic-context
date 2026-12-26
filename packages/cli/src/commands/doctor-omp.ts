import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { isAbsolute, join, resolve } from "node:path";
import {
    formatDreamerTickFailure,
    getDreamerTickFailure,
} from "@magic-context/core/features/magic-context/dreamer/tick-failure";
import type { ContextDatabase } from "@magic-context/core/features/magic-context/storage";
import {
    getMagicContextStorageResolution,
    isMagicContextStorageOutsideEngram,
} from "@magic-context/core/shared/data-path";
import {
    findMalformedModelReferences,
    formatMalformedModelReference,
} from "@magic-context/core/shared/model-resolution";
import { loadPiConfig } from "@magic-context/pi-core/config";
import { parse as parseJsonc, stringify as stringifyJsonc } from "comment-json";
import { OmpAdapter } from "../adapters/omp";
import { writeFileAtomic } from "../lib/atomic-write";
import {
    hasUserConfigLocationMigrationRefusal,
    migrateConfigLocationsForCli,
} from "../lib/config-location-migration";
import { openExistingContextDatabase } from "../lib/database-access";
import { formatDatabaseRepairGuidance } from "../lib/database-repair-guidance";
import {
    formatGithubIssueFallback,
    type GhCommandResult,
    submitGithubIssue,
} from "../lib/github-issue";
import { checkHostSqliteRuntimes } from "../lib/host-sqlite-runtime";
import { capBodyToGithubLimit, getLogSessionIds, prepareIssueReport } from "../lib/issue-body";
import { describeUncopiedLegacyStore } from "../lib/legacy-store-notice";
import { formatLogFileInspection, inspectMagicContextLogs, readLogLines } from "../lib/log-lines";
import {
    detectOmpBinary,
    getOmpSetting,
    getOmpVersion,
    listOmpPlugins,
    OMP_PLUGIN_PACKAGE,
    type OmpBinaryInfo,
    runOmpCommand,
} from "../lib/omp-helpers";
import { checkOmpHideSecrets, collectHideSecretsSources } from "../lib/omp-hide-secrets";
import {
    getOmpAgentDir,
    getOmpConfigPath,
    getOmpNonGlobalConfigSources,
    getOmpPackageDir,
    getOmpPluginsLockPath,
    getOmpSessionsRoot,
    getOmpUserConfigPath,
} from "../lib/paths";
import { findPiTokenizerIssues } from "../lib/pi-tokenizer-doctor";
import { type PromptIO, promptIO } from "../lib/prompts";
import { compareSemverPrecedence } from "./doctor-opencode2-cache";

const MIN_OMP_VERSION = "17.1.7";
const MIN_OMP_CODEX_WEBSOCKET_VERSION = "18.4.4";
/**
 * First Oh My Pi release whose extension context carries the agent identity
 * (`ctx.agent`), which Magic Context reads to tell spawned task agents from a
 * person's session. The host's changelog for 18.3.2 lists the addition of
 * `ctx.agent`; 18.3.1 and older do not have the field.
 */
const MIN_OMP_EXTENSION_AGENT_IDENTITY_VERSION = "18.3.2";
const OMP_PLUGIN_UPGRADE = `Run \`omp plugin install ${OMP_PLUGIN_PACKAGE}@latest\`, then restart running Oh My Pi sessions.`;
type Status = "pass" | "warn" | "fail" | "info";
interface PluginVersions {
    installedVersion: string;
    cliVersion: string;
}
interface CheckResult {
    status: Status;
    message: string;
    /** Fixed text with no paths or values, used verbatim by the issue report. */
    issueMessage?: string;
    outdatedPlugin?: PluginVersions;
}
interface RepairPlan {
    installPlugin: boolean;
    disableCompaction: boolean;
    disableMemory: boolean;
    writeUserConfig: boolean;
}
interface HealthReport {
    results: CheckResult[];
    repairPlan: RepairPlan;
    pluginVersion: string | null;
    ompVersion: string | null;
    logFiles: ReturnType<DoctorDeps["inspectMagicContextLogs"]>;
    pass: number;
    warn: number;
    fail: number;
}
interface DoctorDeps {
    prompts: PromptIO;
    detectOmpBinary: () => OmpBinaryInfo | null;
    getOmpVersion: typeof getOmpVersion;
    getOmpSetting: typeof getOmpSetting;
    listOmpPlugins: typeof listOmpPlugins;
    runOmpCommand: typeof runOmpCommand;
    openExistingContextDatabase: typeof openExistingContextDatabase;
    now: () => Date;
    inspectMagicContextLogs: typeof inspectMagicContextLogs;
    execFileSync: typeof execFileSync;
    spawnSync: typeof spawnSync;
}

export interface RunOmpDoctorOptions {
    force?: boolean;
    fix?: boolean;
    issue?: boolean;
    /** With `issue`, write the report here without prompting (relative to `cwd`). */
    report?: string;
    cwd?: string;
    prompts?: PromptIO;
    deps?: Partial<DoctorDeps>;
}

const DEFAULT_DEPS: DoctorDeps = {
    prompts: promptIO,
    detectOmpBinary,
    getOmpVersion,
    getOmpSetting,
    listOmpPlugins,
    runOmpCommand,
    openExistingContextDatabase,
    now: () => new Date(),
    inspectMagicContextLogs,
    execFileSync,
    spawnSync,
};

function parseSemver(value: string | null): [number, number, number] | null {
    const match = value?.match(/(\d+)\.(\d+)\.(\d+)/);
    return match ? [Number(match[1]), Number(match[2]), Number(match[3])] : null;
}

function isOlderThan(value: string | null, minimum: string): boolean {
    const left = parseSemver(value);
    const right = parseSemver(minimum);
    if (!left || !right) return false;
    for (let index = 0; index < left.length; index += 1) {
        if (left[index] !== right[index]) return left[index] < right[index];
    }
    return false;
}

export function isInstalledPluginOutdated(installedVersion: string, cliVersion: string): boolean {
    const comparison = compareSemverPrecedence(installedVersion, cliVersion);
    return comparison !== null && comparison < 0;
}

function outdatedPluginMessage({ installedVersion, cliVersion }: PluginVersions): string {
    return `${OMP_PLUGIN_PACKAGE} ${installedVersion} is older than Magic Context CLI ${cliVersion}. ${OMP_PLUGIN_UPGRADE}`;
}

function add(results: CheckResult[], status: Status, message: string): void {
    results.push({ status, message });
}

function printResult(prompts: PromptIO, result: CheckResult): void {
    const line = `${result.status.toUpperCase()} ${result.message}`;
    if (result.status === "pass") prompts.log.success(line);
    else if (result.status === "warn") prompts.log.warn(line);
    else if (result.status === "info") prompts.log.info(line);
    else prompts.log.error(line);
}

function selfVersion(): string {
    const req = createRequire(import.meta.url);
    for (const path of ["../../package.json", "../package.json"]) {
        try {
            const value = req(path) as { version?: unknown };
            if (typeof value.version === "string") return value.version;
        } catch {
            // Try the source/published alternate layout.
        }
    }
    return "unknown";
}

function readConfig(path: string): { error?: string } {
    if (!existsSync(path)) return {};
    try {
        const parsed = parseJsonc(readFileSync(path, "utf-8"));
        return parsed && typeof parsed === "object" && !Array.isArray(parsed)
            ? {}
            : { error: "top level is not an object" };
    } catch (error) {
        return { error: error instanceof Error ? error.message : String(error) };
    }
}

function pluginDeclaresOmp(path: string | undefined): boolean | null {
    if (!path) return null;
    try {
        const pkg = JSON.parse(readFileSync(join(path, "package.json"), "utf-8")) as {
            omp?: { extensions?: unknown };
            pi?: { extensions?: unknown };
        };
        return Array.isArray(pkg.omp?.extensions) || Array.isArray(pkg.pi?.extensions);
    } catch {
        return null;
    }
}

async function runHealthChecks(options: {
    cwd: string;
    prompts: PromptIO;
    deps: DoctorDeps;
    quiet?: boolean;
}): Promise<HealthReport> {
    const results: CheckResult[] = [];
    let pluginVersion: string | null = null;
    let ompVersion: string | null = null;
    const repairPlan: RepairPlan = {
        installPlugin: false,
        disableCompaction: false,
        disableMemory: false,
        writeUserConfig: false,
    };
    const omp = options.deps.detectOmpBinary();
    if (!omp) {
        add(results, "fail", "OMP binary not found on PATH or in standard user bin directories");
    } else {
        const version = options.deps.getOmpVersion(omp.path);
        ompVersion = version;
        if (
            !isOlderThan(version, MIN_OMP_VERSION) &&
            isOlderThan(version, MIN_OMP_CODEX_WEBSOCKET_VERSION)
        ) {
            add(
                results,
                "warn",
                `Oh My Pi ${version}: Magic Context refuses ChatGPT (Codex) WebSocket follow-ups on this version. Run \`omp update\` or turn off WebSockets with \`omp config set providers.openaiWebsockets off\`.`,
            );
        }
        if (
            !isOlderThan(version, MIN_OMP_VERSION) &&
            isOlderThan(version, MIN_OMP_EXTENSION_AGENT_IDENTITY_VERSION)
        ) {
            add(
                results,
                "warn",
                `Oh My Pi ${version}: this version does not tell extensions which sessions are spawned task agents, so Magic Context manages every spawned agent as a full session, with its own history summaries and memory. Run \`omp update\` to get ${MIN_OMP_EXTENSION_AGENT_IDENTITY_VERSION} or newer.`,
            );
        }
        const plugins = options.deps.listOmpPlugins(omp.path);
        if (!plugins) {
            add(results, "fail", "`omp plugin list --json` failed or returned invalid JSON");
        } else {
            const plugin = plugins.find((entry) => entry.name === OMP_PLUGIN_PACKAGE);
            pluginVersion = plugin?.version ?? null;
            if (!plugin) {
                add(
                    results,
                    "info",
                    `${version ? `Oh My Pi ${version}` : "Oh My Pi"} found; Magic Context is not installed there (run setup to add it)`,
                );
                repairPlan.installPlugin = true;
            } else {
                if (!version) {
                    add(results, "fail", `OMP at ${omp.path} could not report its version`);
                } else if (isOlderThan(version, MIN_OMP_VERSION)) {
                    add(
                        results,
                        "fail",
                        `OMP ${version} is older than tested minimum ${MIN_OMP_VERSION}`,
                    );
                } else add(results, "pass", `OMP ${version} detected at ${omp.path}`);

                if (!plugin.enabled) {
                    add(results, "fail", `${OMP_PLUGIN_PACKAGE} is installed but disabled in OMP`);
                    repairPlan.installPlugin = true;
                } else {
                    const cliVersion = selfVersion();
                    if (isInstalledPluginOutdated(plugin.version, cliVersion)) {
                        const outdatedPlugin = { installedVersion: plugin.version, cliVersion };
                        results.push({
                            status: "warn",
                            message: outdatedPluginMessage(outdatedPlugin),
                            outdatedPlugin,
                        });
                    } else {
                        add(results, "pass", `${OMP_PLUGIN_PACKAGE} ${plugin.version} is enabled`);
                    }
                    const manifest = pluginDeclaresOmp(plugin.path);
                    if (manifest === true)
                        add(results, "pass", "Plugin exposes an OMP/Pi extension manifest");
                    else if (manifest === false)
                        add(results, "fail", "Installed plugin has no OMP/Pi extension manifest");
                    else add(results, "warn", "Could not inspect the installed plugin manifest");
                }

                if (plugin.path)
                    results.push(
                        ...findPiTokenizerIssues([plugin.path], {
                            cwd: options.cwd,
                            executablePath: omp.path,
                            harness: "omp",
                        }),
                    );

                const compaction = options.deps.getOmpSetting(omp.path, "compaction.enabled");
                if (compaction === false) add(results, "pass", "OMP native compaction is disabled");
                else if (compaction === true) {
                    add(
                        results,
                        "fail",
                        "OMP native compaction is enabled and conflicts with Magic Context",
                    );
                    repairPlan.disableCompaction = true;
                } else add(results, "fail", "Could not read OMP compaction.enabled");

                const memory = options.deps.getOmpSetting(omp.path, "memory.backend");
                if (memory === "off")
                    add(results, "pass", "OMP automatic memory backend is disabled");
                else if (typeof memory === "string") {
                    add(
                        results,
                        "fail",
                        `OMP memory.backend=${memory} duplicates Magic Context memory injection`,
                    );
                    repairPlan.disableMemory = true;
                } else add(results, "fail", "Could not read OMP memory.backend");

                for (const check of checkOmpHideSecrets(collectHideSecretsSources(options.cwd)))
                    results.push(check);

                const nonGlobalSources = getOmpNonGlobalConfigSources(options.cwd);
                if (
                    nonGlobalSources.length > 0 &&
                    (repairPlan.disableCompaction || repairPlan.disableMemory)
                ) {
                    add(
                        results,
                        "warn",
                        "OMP project/overlay config owns effective conflicting settings; automatic global repair is disabled: " +
                            nonGlobalSources.join(", "),
                    );
                }

                const reportedAgentDir = options.deps.runOmpCommand(
                    omp.path,
                    ["config", "path"],
                    10_000,
                );
                if (!reportedAgentDir.ok) {
                    add(results, "warn", "Could not verify OMP active agent directory");
                } else {
                    const reportedPath = resolve(reportedAgentDir.stdout);
                    const expectedPath = resolve(getOmpAgentDir());
                    if (reportedPath === expectedPath) {
                        add(results, "pass", `OMP agent directory resolved to ${getOmpAgentDir()}`);
                    } else {
                        add(
                            results,
                            "fail",
                            `OMP reports agent directory ${reportedAgentDir.stdout}, but Magic Context resolved ${getOmpAgentDir()}`,
                        );
                    }
                }
            }
        }
    }

    const userConfigPath = getOmpUserConfigPath();
    if (!existsSync(userConfigPath)) {
        add(results, "warn", `No Magic Context user config at ${userConfigPath}`);
        repairPlan.writeUserConfig = true;
    } else {
        const parsed = readConfig(userConfigPath);
        if (parsed.error) add(results, "fail", `Invalid Magic Context config: ${parsed.error}`);
        else add(results, "pass", `Magic Context config parses: ${userConfigPath}`);
    }
    const loaded = loadPiConfig({ cwd: options.cwd });
    if (loaded.warnings.length === 0)
        add(results, "pass", "Magic Context runtime config loads successfully");
    else for (const warning of loaded.warnings.slice(0, 5)) add(results, "warn", warning);
    // OMP reads its own harness blocks, or the Pi blocks when it has none.
    for (const ref of findMalformedModelReferences(loaded.config, "omp")) {
        add(results, "fail", formatMalformedModelReference(ref));
    }

    const storage = getMagicContextStorageResolution();
    const dbPath = join(storage.path, "context.db");
    if (isMagicContextStorageOutsideEngram(storage.path)) {
        add(
            results,
            "warn",
            `Magic Context storage is at ${storage.path}, outside the folder Engram backs up (~/.local/share/cortexkit/magic-context). It is not included in CortexKit backups.`,
        );
    }
    add(results, "info", `Shared storage: ${storage.path} (source: ${storage.source})`);
    if (!existsSync(dbPath)) {
        const uncopied = describeUncopiedLegacyStore(dbPath);
        if (uncopied) add(results, "warn", uncopied);
        else add(results, "info", `Shared context DB will be created at ${dbPath}`);
    } else {
        let db: ContextDatabase | null = null;
        try {
            db = options.deps.openExistingContextDatabase(dbPath, { readonly: true });
            const integrity = db?.prepare("PRAGMA integrity_check").get() as
                | { integrity_check?: unknown }
                | undefined;
            if (integrity?.integrity_check === "ok")
                add(results, "pass", "SQLite integrity_check: ok");
            else
                add(
                    results,
                    "fail",
                    `SQLite integrity_check: ${String(integrity?.integrity_check)}\n${formatDatabaseRepairGuidance(dbPath)}`,
                );
            const tickFailure = db ? getDreamerTickFailure(db) : null;
            if (tickFailure) add(results, "warn", formatDreamerTickFailure(tickFailure));
            else if (db) add(results, "pass", "Background maintenance completed its last pass");
        } catch (error) {
            add(
                results,
                "fail",
                `Could not inspect shared DB: ${String(error)}\n${formatDatabaseRepairGuidance(dbPath)}`,
            );
        } finally {
            db?.close();
        }
    }

    add(results, "info", `OMP config: ${getOmpConfigPath()}`);
    add(results, "info", `OMP plugin lock: ${getOmpPluginsLockPath()}`);
    add(results, "info", `OMP sessions: ${getOmpSessionsRoot()}`);
    const packageDir = getOmpPackageDir();
    if (packageDir) add(results, "info", `OMP package override: ${packageDir}`);
    for (const source of getOmpNonGlobalConfigSources(options.cwd)) {
        add(results, "info", `OMP non-global config: ${source}`);
    }
    const logFiles = options.deps.inspectMagicContextLogs("omp");
    if (omp && pluginVersion !== null) {
        for (const result of checkHostSqliteRuntimes([
            { harness: "omp", binaryPath: omp.path, files: logFiles },
        ])) {
            add(results, result.status, result.message);
        }
    }
    const existingLogFiles = logFiles.filter((file) => file.exists);
    if (existingLogFiles.length === 0) {
        add(
            results,
            "info",
            `No OMP runtime log yet; checked: ${logFiles.map((file) => file.path).join(", ")}`,
        );
    } else {
        for (const file of existingLogFiles) {
            add(results, "info", `OMP runtime log read: ${formatLogFileInspection(file)}`);
        }
    }

    if (!options.quiet) for (const result of results) printResult(options.prompts, result);
    return {
        results,
        repairPlan,
        pluginVersion,
        ompVersion,
        logFiles,
        pass: results.filter((result) => result.status === "pass").length,
        warn: results.filter((result) => result.status === "warn").length,
        fail: results.filter((result) => result.status === "fail").length,
    };
}

function writeDefaultConfig(path: string): void {
    // Only the editor schema reference: writing every schema default explicitly
    // would pin those values, so later default changes would never take effect.
    const config = {
        $schema:
            "https://raw.githubusercontent.com/cortexkit/magic-context/master/assets/magic-context.schema.json",
    };
    writeFileAtomic(path, `${stringifyJsonc(config, null, 2)}\n`, { ownerOnly: true });
}

async function repair(
    plan: RepairPlan,
    deps: DoctorDeps,
    prompts: PromptIO,
    cwd: string,
): Promise<number> {
    let fixed = 0;
    if (plan.writeUserConfig && !existsSync(getOmpUserConfigPath())) {
        writeDefaultConfig(getOmpUserConfigPath());
        prompts.log.success(`Wrote default Magic Context config to ${getOmpUserConfigPath()}`);
        fixed += 1;
    }
    const omp = deps.detectOmpBinary();
    if (!omp) return fixed;
    if (plan.installPlugin) {
        const result = await new OmpAdapter().ensurePluginEntry();
        if (result.ok) {
            prompts.log.success(result.message);
            fixed += 1;
        } else prompts.log.error(result.message);
    }
    const nonGlobalSources = getOmpNonGlobalConfigSources(cwd);
    for (const [enabled, key, value] of [
        [plan.disableCompaction, "compaction.enabled", "false"],
        [plan.disableMemory, "memory.backend", "off"],
    ] as const) {
        if (!enabled) continue;
        if (nonGlobalSources.length > 0) {
            prompts.log.error(
                `Refusing to set global OMP ${key}: effective settings include ${nonGlobalSources.join(", ")}`,
            );
            continue;
        }
        const result = deps.runOmpCommand(omp.path, ["config", "set", key, value], 10_000);
        if (result.ok) {
            prompts.log.success(`Set OMP ${key}=${value}`);
            fixed += 1;
        } else prompts.log.error(result.stderr || `Could not set OMP ${key}`);
    }

    return fixed;
}

function timestamp(date: Date): string {
    return date
        .toISOString()
        .replace(/[-:]/g, "")
        .replace(/\.\d{3}Z$/, "Z");
}

function ompIssueBody(
    description: string,
    report: HealthReport,
    logLines: string[],
    sessionFilter: string | null,
    cwd: string,
): string {
    const LOG_TAIL_LINES = 400;
    const { privacy, recentLog, recentErrorLines } = prepareIssueReport(
        report,
        logLines,
        sessionFilter,
        [cwd],
    );

    return [
        "## Description",
        privacy.userText(description),
        "",
        privacy.notice,
        "",
        "## Environment",
        `- Magic Context plugin: ${report.pluginVersion ? `v${privacy.report(report.pluginVersion, "pluginVersion")}` : "not installed"}`,
        `- Oh My Pi: ${report.ompVersion ? privacy.report(report.ompVersion, "ompVersion") : "not detected"}`,
        `- OS: ${process.platform} ${process.arch}`,
        `- Runtime: Node.js ${process.version}`,
        "",
        "## OMP diagnostics",
        `- Magic Context CLI: v${selfVersion()}`,
        ...report.results.map((result) => {
            const message = result.outdatedPlugin
                ? outdatedPluginMessage(privacy.report(result.outdatedPlugin))
                : (result.issueMessage ?? privacy.healthMessage(result.message));
            return `- ${result.status.toUpperCase()}: ${message}`;
        }),
        "",
        "## Recent errors (last 20, sanitized)",
        recentErrorLines.length === 0
            ? "_No error-shaped log lines found in recent history._"
            : ["```", recentErrorLines.join("\n"), "```"].join("\n"),
        "",
        `## Log (last ${LOG_TAIL_LINES} lines, sanitized)`,
        "```",
        recentLog || "<no log output>",
        "```",
    ].join("\n");
}

function writeOmpIssueReport(
    path: string,
    fullBodyMarkdown: string,
): {
    path: string;
    bodyMarkdown: string;
    fullPath?: string;
    truncated: boolean;
} {
    const bodyMarkdown = capBodyToGithubLimit(fullBodyMarkdown);
    const truncated = bodyMarkdown !== fullBodyMarkdown;
    writeFileAtomic(path, `${bodyMarkdown}\n`);
    const fullPath = truncated ? `${path}.full.md` : undefined;
    if (fullPath) writeFileAtomic(fullPath, `${fullBodyMarkdown}\n`);
    return { path, bodyMarkdown, ...(fullPath ? { fullPath } : {}), truncated };
}

function runGhCommandWithDeps(deps: DoctorDeps, args: string[]): GhCommandResult {
    if (args[0] === "issue") {
        const result = deps.spawnSync("gh", args, {
            windowsHide: true,
            encoding: "utf-8",
            stdio: ["ignore", "pipe", "pipe"],
        });
        return {
            status: result.status,
            stdout: String(result.stdout ?? ""),
            stderr: String(result.stderr ?? ""),
        };
    }

    try {
        const output = deps.execFileSync("gh", args, {
            windowsHide: true,
            encoding: "utf-8",
            stdio: ["ignore", "pipe", "pipe"],
        });
        return { status: 0, stdout: String(output ?? ""), stderr: "" };
    } catch (error) {
        const result = error as { status?: number; stdout?: unknown; stderr?: unknown };
        return {
            status: typeof result.status === "number" ? result.status : 1,
            stdout: String(result.stdout ?? ""),
            stderr: String(result.stderr ?? ""),
        };
    }
}

async function runIssueFlow(options: {
    cwd: string;
    prompts: PromptIO;
    deps: DoctorDeps;
    reportPath?: string;
}): Promise<number> {
    if (options.reportPath) {
        // Scripted runs (CI, bug templates) need a report without prompts.
        const report = await runHealthChecks({ ...options, quiet: true });
        const path = isAbsolute(options.reportPath)
            ? options.reportPath
            : join(options.cwd, options.reportPath);
        const bundle = writeOmpIssueReport(
            path,
            ompIssueBody(
                "Generated non-interactively by `doctor --issue --report`.",
                report,
                readLogLines(report.logFiles),
                null,
                options.cwd,
            ),
        );
        options.prompts.log.success(
            bundle.fullPath
                ? `Sanitized report written to ${bundle.path}; full report at ${bundle.fullPath}`
                : `Sanitized report written to ${bundle.path}`,
        );
        return 0;
    }

    const title = await options.prompts.text("Issue title", {
        placeholder: "Short summary of the OMP problem",
        validate: (value) => (value.trim() ? undefined : "Title is required"),
    });
    const description = await options.prompts.text("Issue description", {
        placeholder: "What happened, expected behavior, and reproduction steps",
        validate: (value) => (value.trim() ? undefined : "Description is required"),
    });
    const report = await runHealthChecks({ ...options, quiet: true });
    const logLines = readLogLines(report.logFiles);
    const sessionIds = getLogSessionIds(logLines);
    let sessionFilter: string | null = null;
    if (sessionIds.length > 1) {
        const choice = await options.prompts.selectOne(
            "Which OMP session is this issue about? (filters log lines from other sessions)",
            [
                ...sessionIds.map((sessionId, index) => ({
                    label: `${sessionId}${index === 0 ? " (most recent)" : ""}`,
                    value: sessionId,
                })),
                { label: "All sessions (no filtering)", value: "__all__" },
            ],
        );
        sessionFilter = choice === "__all__" ? null : choice;
    }

    const path = join(options.cwd, `magic-context-omp-issue-${timestamp(options.deps.now())}.md`);
    const bundle = writeOmpIssueReport(
        path,
        ompIssueBody(description, report, logLines, sessionFilter, options.cwd),
    );
    options.prompts.log.success(
        bundle.fullPath
            ? `Sanitized report written to ${bundle.path}; full report at ${bundle.fullPath}`
            : `Sanitized report written to ${bundle.path}`,
    );
    if (await options.prompts.confirm("Submit this issue on GitHub now?", false)) {
        const result = submitGithubIssue(`[omp] ${title}`, bundle.path, (args) =>
            runGhCommandWithDeps(options.deps, args),
        );
        if (result.ok) {
            options.prompts.log.success(result.output);
        } else {
            options.prompts.log.warn(
                formatGithubIssueFallback(result, bundle.fullPath ?? bundle.path),
            );
        }
    }
    options.prompts.log.info(
        `Open https://github.com/cortexkit/magic-context/issues/new and drag ${bundle.fullPath ?? bundle.path} into the issue`,
    );
    return 0;
}

export async function runDoctor(options: RunOmpDoctorOptions = {}): Promise<number> {
    const deps: DoctorDeps = {
        ...DEFAULT_DEPS,
        prompts: options.prompts ?? DEFAULT_DEPS.prompts,
        ...options.deps,
    };
    const prompts = options.prompts ?? deps.prompts;
    const cwd = options.cwd ?? process.cwd();
    const migrationWarnings = migrateConfigLocationsForCli(cwd, prompts.log);
    const migrationRefused = hasUserConfigLocationMigrationRefusal(migrationWarnings);
    if (options.issue) return runIssueFlow({ cwd, prompts, deps, reportPath: options.report });

    prompts.intro("Magic Context for Oh My Pi (OMP) Doctor");
    const first = await runHealthChecks({ cwd, prompts, deps });
    prompts.log.message(`Summary: PASS ${first.pass} / WARN ${first.warn} / FAIL ${first.fail}`);
    if (options.fix || options.force) {
        // Changed extension modules need a restart: https://omp.sh/docs/plugins#reload-an-active-session
        prompts.log.info(
            `Doctor does not upgrade the installed Oh My Pi plugin. ${OMP_PLUGIN_UPGRADE}`,
        );
    }
    if (options.fix && !options.force) {
        prompts.log.info("Oh My Pi config repairs need --force.");
    }
    if (!options.force) return first.fail === 0 ? 0 : 1;
    if (first.fail === 0 && !first.repairPlan.writeUserConfig) return 0;
    if (migrationRefused && first.repairPlan.writeUserConfig) {
        first.repairPlan.writeUserConfig = false;
        prompts.log.error(
            "Refusing to write a default shared config while legacy user-config migration is unresolved.",
        );
    }

    const fixed = await repair(first.repairPlan, deps, prompts, cwd);
    prompts.log.info(`Applied ${fixed} repair(s); re-checking`);
    const second = await runHealthChecks({ cwd, prompts, deps });
    prompts.log.message(`Summary: PASS ${second.pass} / WARN ${second.warn} / FAIL ${second.fail}`);
    return second.fail === 0 ? 0 : 1;
}
