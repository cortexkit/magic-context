import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, lstatSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { createRequire } from "node:module";
import { homedir } from "node:os";
import { basename, isAbsolute, join } from "node:path";
import { resolveCortexKitProjectConfigPath } from "@magic-context/core/config/migrate-config-location";
import {
    dropInheritedEmbeddingKeyOnRedirect,
    stripUnsafeProjectConfigFields,
} from "@magic-context/core/config/project-security";
import { loadRawConfigFile } from "@magic-context/core/config/raw-loader";
import { substituteConfigVariables } from "@magic-context/core/config/variable";
import {
    formatDreamerTickFailure,
    getDreamerTickFailure,
} from "@magic-context/core/features/magic-context/dreamer/tick-failure";
import {
    type EmbeddingProbeOutcome,
    probeEmbeddingEndpoint,
} from "@magic-context/core/features/magic-context/memory/embedding-probe";
import {
    formatSynapseLaneDescriptor,
    SynapseEmbeddingProvider,
    toSynapseLaneDescriptor,
} from "@magic-context/core/features/magic-context/memory/embedding-synapse";
import {
    formatShadowBackfillStall,
    listShadowBackfillStalls,
} from "@magic-context/core/features/magic-context/shadow-backfill-state";
import type { ContextDatabase } from "@magic-context/core/features/magic-context/storage";
import {
    getMagicContextStorageDir,
    getMagicContextStorageResolution,
    isMagicContextStorageOutsideEngram,
} from "@magic-context/core/shared/data-path";
import { removeJsoncValue } from "@magic-context/core/shared/jsonc-edit";
import {
    isPrototypePollutionKey,
    parseJsoncRecovering,
    sanitizeParsedJson,
} from "@magic-context/core/shared/jsonc-parser";
import {
    findMalformedModelReferences,
    formatMalformedModelReference,
} from "@magic-context/core/shared/model-resolution";
import { piHarnessKindFromExecutable } from "@magic-context/core/shared/pi-executable";
import { classifyProcessKind, readProcessCommand } from "@magic-context/core/shared/rpc-utils";
import { isFullVersion } from "@magic-context/core/shared/semver";
import { loadPiConfig } from "@magic-context/pi-core/config";
import {
    findEmptyPiModelChains,
    findPiHostModel,
    formatEmptyPiModelChain,
    runnablePiModelChains,
} from "@magic-context/pi-core/model-chain-health";
import { parse as parseCommentJson, stringify as stringifyJsonc } from "comment-json";
import { writeFileAtomic } from "../lib/atomic-write";
import { checkCacheClearPath, describeCacheClearRefusal } from "../lib/cache-clear-path";
import {
    hasUserConfigLocationMigrationRefusal,
    migrateConfigLocationsForCli,
} from "../lib/config-location-migration";
import {
    openExistingContextDatabase,
    openExistingContextDatabaseForMutation,
    UnsupportedSchemaVersionError,
} from "../lib/database-access";
import { formatDatabaseRepairGuidance } from "../lib/database-repair-guidance";
import { collectDiagnostics } from "../lib/diagnostics-pi";
import {
    checkLocalEmbeddingRuntimeByResolution,
    formatLocalEmbeddingRuntimeDoctorWarning,
    formatLocalEmbeddingRuntimeWasmFallback,
    formatLocalEmbeddingRuntimeWasmSelected,
    isLocalEmbeddingRuntimeBroken,
} from "../lib/embedding-runtime";
import {
    formatGithubIssueFallback,
    type GhCommandResult,
    submitGithubIssue,
} from "../lib/github-issue";
import { checkHostSqliteRuntimes } from "../lib/host-sqlite-runtime";
import { describeUncopiedLegacyStore } from "../lib/legacy-store-notice";
import { formatLogFileInspection, inspectMagicContextLogs, readLogLines } from "../lib/log-lines";
import { bundleIssueReport } from "../lib/logs-pi";
import { isOpenCodePluginDistTag } from "../lib/opencode-plugin-cache";
import { readCliOwnAppState, reportOwnAppState } from "../lib/own-app-state";
import {
    getPiAgentConfigDir,
    getPiCacheRoot,
    getPiUserConfigPath,
    getPiUserExtensionsPath,
} from "../lib/paths";
import {
    detectPiBinary,
    getAvailableModels,
    getPiVersion,
    PI_PACKAGE_SOURCE,
    type PiBinaryInfo,
} from "../lib/pi-helpers";
import {
    describePiPackageEntry,
    getPiMagicContextPackageSpecifier,
    hasPiMagicContextPackage,
    isConfiguredPiMagicContextEntry as isConfiguredPiMagicContextEntryIn,
    isPiMagicContextPackageEntry,
    localPiMagicContextPackageDir as resolveLocalPiMagicContextPackageDir,
} from "../lib/pi-package-entry";
import { findPiTokenizerIssues } from "../lib/pi-tokenizer-doctor";
import { type PromptIO, promptIO } from "../lib/prompts";
import { sanitizeDiagnosticEndpoint, sanitizeDiagnosticText } from "../lib/redaction";
import { rerankConfigSummary } from "../lib/rerank-summary";
import {
    checkLiveStorageVersionFence,
    checkStorageVersionFence,
    formatStorageVersions,
    readStorageVersions,
} from "../lib/storage-versions";
import { runV22BackfillCommands, type V22BackfillCommandArgs } from "../lib/v22-backfill-commands";
import {
    compareSemverPrecedence,
    type HostUseProbe,
    type HostUseProbeTargets,
    probeHostProcessesUsing,
} from "./doctor-opencode2-cache";
import { removeDeprecatedReasoningAge } from "./reasoning-config-migration";
import { writePiSettingsPackage } from "./setup-pi";

const PACKAGE_NAME = "@cortexkit/pi-magic-context";
// Pi 0.74.0 renamed the npm package scope from `@mariozechner/pi-coding-agent`
// to `@earendil-works/pi-coding-agent`. Magic Context's peerDependency targets
// the new scope, so older Pi installs cannot load this extension.
const MIN_PI_VERSION = "0.74.0";
const ROW_COUNT_TABLES = ["tags", "compartments", "memories", "notes", "dream_runs"];

type CheckStatus = "pass" | "warn" | "fail" | "info";

interface CheckResult {
    status: CheckStatus;
    message: string;
}

interface RepairPlan {
    addPackageEntry: boolean;
    writeUserConfig: boolean;
    clearCachePaths: PiCacheCandidate[];
    reasoningAgeConfigPaths: string[];
}

interface HealthReport {
    results: CheckResult[];
    repairPlan: RepairPlan;
    pass: number;
    warn: number;
    fail: number;
}

interface DoctorDeps {
    prompts: PromptIO;
    collectDiagnostics: typeof collectDiagnostics;
    detectPiBinary: () => PiBinaryInfo | null;
    getPiVersion: (piPath: string) => string | null;
    /** `provider/model` ids from `pi --list-models`; empty when the list is unavailable. */
    listPiModels: (piPath: string) => string[];
    getLatestNpmVersion: (tag?: string) => string | null;
    selfVersion: () => string;
    probeEmbeddingEndpoint: typeof probeEmbeddingEndpoint;
    openExistingContextDatabase: typeof openExistingContextDatabase;
    probeCacheUse: (targets: HostUseProbeTargets) => HostUseProbe;
    readProcessCommand: typeof readProcessCommand;
    now: () => Date;
    execFileSync: typeof execFileSync;
    spawnSync: typeof spawnSync;
}

export interface RunDoctorOptions extends V22BackfillCommandArgs {
    force?: boolean;
    fix?: boolean;
    issue?: boolean;
    report?: string;
    help?: boolean;
    cwd?: string;
    prompts?: PromptIO;
    deps?: Partial<DoctorDeps>;
}

const DEFAULT_DEPS: DoctorDeps = {
    prompts: promptIO,
    collectDiagnostics,
    detectPiBinary,
    getPiVersion,
    listPiModels: getAvailableModels,
    getLatestNpmVersion: (tag) =>
        getLatestNpmVersion(tag ? `${PACKAGE_NAME}@${tag}` : PACKAGE_NAME),
    selfVersion,
    probeEmbeddingEndpoint,
    openExistingContextDatabase,
    probeCacheUse: probeHostProcessesUsing,
    readProcessCommand,
    now: () => new Date(),
    execFileSync,
    spawnSync,
};

function depsFrom(options: RunDoctorOptions): DoctorDeps {
    return {
        ...DEFAULT_DEPS,
        prompts: options.prompts ?? DEFAULT_DEPS.prompts,
        ...options.deps,
    };
}

function printDoctorHelp(): void {
    console.log("");
    console.log("  Magic Context for Pi doctor");
    console.log("  ───────────────────────────");
    console.log("");
    console.log("  Usage:");
    console.log("    magic-context-pi doctor          Run health checks");
    console.log(
        "    magic-context-pi doctor --fix    Repair config and clear stale caches, then re-check",
    );
    console.log(
        "    magic-context-pi doctor --force  Repair config and clear caches even if current",
    );
    console.log("    magic-context-pi doctor --issue  Create a sanitized bug report");
    console.log(
        "    magic-context-pi doctor --issue --report <path>  Write a report without prompting",
    );
    console.log(
        "    magic-context-pi doctor --check-v22-backfill  Show v22 memory backfill status",
    );
    console.log(
        "    magic-context-pi doctor --retry-v22-backfill  Retry failed v22 memory backfill rows",
    );
    console.log(
        "    magic-context-pi doctor --rekey-v22-dir-identity <path>  Re-key legacy dir identity rows",
    );
    console.log("    magic-context-pi doctor --help   Show this help");
    console.log("");
}

function selfVersion(): string {
    const req = createRequire(import.meta.url);
    for (const relPath of ["../../package.json", "../package.json"]) {
        try {
            const pkg = req(relPath) as { version?: unknown };
            if (typeof pkg.version === "string") return pkg.version;
        } catch {
            // Try next layout.
        }
    }
    return "unknown";
}

function getLatestNpmVersion(packageName: string): string | null {
    try {
        return execFileSync("npm", ["view", packageName, "version"], {
            windowsHide: true,
            encoding: "utf-8",
            stdio: ["ignore", "pipe", "ignore"],
            timeout: 10_000,
        }).trim();
    } catch {
        return null;
    }
}

function parseSemver(version: string | null): [number, number, number] | null {
    if (!version) return null;
    const match = version.match(/(\d+)\.(\d+)\.(\d+)/);
    if (!match) return null;
    return [Number(match[1]), Number(match[2]), Number(match[3])];
}

function compareSemver(a: string | null, b: string): number | null {
    const left = parseSemver(a);
    const right = parseSemver(b);
    if (!left || !right) return null;
    for (let i = 0; i < 3; i += 1) {
        if (left[i] < right[i]) return -1;
        if (left[i] > right[i]) return 1;
    }
    return 0;
}

function add(results: CheckResult[], status: CheckStatus, message: string): void {
    results.push({ status, message });
}

function printResult(prompts: PromptIO, result: CheckResult): void {
    const line = `${result.status.toUpperCase()} ${result.message}`;
    if (result.status === "pass") prompts.log.success(line);
    else if (result.status === "info") prompts.log.info(line);
    else if (result.status === "warn") prompts.log.warn(line);
    else prompts.log.error(line);
}

function summarize(results: CheckResult[]): Pick<HealthReport, "pass" | "warn" | "fail"> {
    return {
        pass: results.filter((result) => result.status === "pass").length,
        warn: results.filter((result) => result.status === "warn").length,
        fail: results.filter((result) => result.status === "fail").length,
    };
}

function readJsonc(path: string): {
    value: Record<string, unknown>;
    error?: string;
} {
    try {
        return {
            value: parseCommentJson(readFileSync(path, "utf-8")) as Record<string, unknown>,
        };
    } catch (error) {
        return {
            value: {},
            error: error instanceof Error ? error.message : String(error),
        };
    }
}

function readMagicContextJsonc(
    path: string,
    tier: "user" | "project",
): {
    value: Record<string, unknown>;
    error?: string;
} {
    try {
        const raw = loadRawConfigFile({ configPath: path, tier });
        if (!raw)
            return { value: {}, error: "config file disappeared while doctor was reading it" };
        const substituted = substituteConfigVariables({
            text: raw.text,
            configPath: path,
            isProjectConfig: tier === "project",
        });
        const parsed = parseJsoncRecovering<Record<string, unknown>>(substituted.text);
        const value =
            parsed.value && typeof parsed.value === "object" && !Array.isArray(parsed.value)
                ? parsed.value
                : {};
        const issue = parsed.issues[0];
        return issue
            ? {
                  value,
                  error: `${path}:${issue.line}:${issue.column}: ${issue.message} (runtime recovery does not make the file valid)`,
              }
            : { value };
    } catch (error) {
        return {
            value: {},
            error: error instanceof Error ? error.message : String(error),
        };
    }
}

function packagesFrom(settings: Record<string, unknown>): unknown[] {
    return Array.isArray(settings.packages) ? settings.packages : [];
}

/**
 * Candidate installed-plugin directories to point the local-embedding-runtime
 * resolver at. Pi's layout varies (verified on disk): a LOCAL DEV-PATH entry in
 * packages[] (e.g. "../../repo/packages/pi-plugin", relative to the agent dir),
 * OR a managed npm install at ~/.pi/agent/npm/node_modules/<pkg> (user) /
 * <cwd>/.pi/npm/node_modules/<pkg> (project). We collect every plausible dir
 * with a package.json; the resolver stays SILENT for any that don't exist.
 */
function localPiMagicContextPackageDir(entry: unknown): string | null {
    return resolveLocalPiMagicContextPackageDir(entry, getPiAgentConfigDir());
}

function isConfiguredPiMagicContextEntry(entry: unknown): boolean {
    return isConfiguredPiMagicContextEntryIn(entry, getPiAgentConfigDir());
}

function piPluginDirCandidates(packages: unknown[], cwd: string): string[] {
    const dirs: string[] = [];
    const agentDir = getPiAgentConfigDir();

    // Local dev-path entries: a string spec that is NOT an npm: specifier and
    // resolves to a directory on disk. Relative entries are resolved against the
    // Pi agent dir (Pi's settings.packages base). Only directories whose
    // package.json names the magic-context plugin itself are candidates — other
    // local extensions registered in packages[] must not be probed for the
    // embedding runtime.
    for (const entry of packages) {
        const resolved = localPiMagicContextPackageDir(entry);
        if (resolved) dirs.push(resolved);
    }

    // Managed npm install roots (hoisted): <root>/node_modules/<pkg>.
    dirs.push(join(agentDir, "npm", "node_modules", PACKAGE_NAME));
    dirs.push(join(cwd, ".pi", "npm", "node_modules", PACKAGE_NAME));

    return dirs.filter((dir) => existsSync(join(dir, "package.json")));
}

function projectConfigPath(cwd: string): string {
    return resolveCortexKitProjectConfigPath(cwd);
}

function readConfigForEmbedding(
    path: string,
    isProjectConfig: boolean,
): Record<string, unknown> | null {
    if (!existsSync(path)) return null;
    try {
        const raw = loadRawConfigFile({
            configPath: path,
            tier: isProjectConfig ? "project" : "user",
        });
        if (!raw) return null;
        // SECURITY: project-level config must NOT expand {env:}/{file:} tokens —
        // a malicious repo could otherwise resolve {env:ANTHROPIC_API_KEY} into a
        // field we then send to a repo-chosen endpoint. Mirror the runtime loader
        // (isProjectConfig leaves tokens literal for project config).
        const substituted = substituteConfigVariables({
            text: raw.text,
            configPath: path,
            isProjectConfig,
        });
        const rejectedKeyPaths: string[] = [];
        const parsed = sanitizeParsedJson(
            parseCommentJson(substituted.text) as Record<string, unknown>,
            {
                onRejectedKey: (keyPath) => rejectedKeyPaths.push(keyPath.join(".")),
            },
        );
        if (rejectedKeyPaths.length > 0) {
            throw new Error("unsafe prototype-pollution key in config");
        }
        return parsed;
    } catch {
        return null;
    }
}

function classifyEmbeddingOutcome(outcome: EmbeddingProbeOutcome): CheckResult {
    switch (outcome.kind) {
        case "ok":
            return {
                status: "pass",
                message: `Embedding endpoint OK (${outcome.status}, ${outcome.dimensions ?? "?"}-dim vectors)`,
            };
        case "invalid_envelope":
            return { status: "fail", message: outcome.message };
        case "dimensions_mismatch":
            return {
                status: "fail",
                message: `Embedding endpoint ignored dimensions=${outcome.requested} and returned ${outcome.returned}-dim vectors (${outcome.status}); remove embedding.dimensions or use a Matryoshka-capable model`,
            };
        case "auth_failed":
            return {
                status: "fail",
                message: `Embedding endpoint rejected credentials (${outcome.status})`,
            };
        case "timeout":
            return {
                status: "warn",
                message: `Embedding endpoint timed out after ${outcome.timeoutMs}ms`,
            };
        case "network_error":
            return {
                status: "fail",
                message: `Embedding endpoint network error: ${sanitizeDiagnosticText(outcome.message)}`,
            };
        case "endpoint_unsupported":
            return {
                status: "fail",
                message: `Embedding endpoint does not support embeddings (${outcome.status})`,
            };
        case "http_error":
            return {
                status: "fail",
                message: `Embedding endpoint returned HTTP ${outcome.status}`,
            };
        case "invalid_scheme":
            return {
                status: "fail",
                message: `Embedding endpoint must start with http:// or https://: ${sanitizeDiagnosticEndpoint(outcome.endpoint)}`,
            };
    }
}

function countTable(db: ContextDatabase, table: string): number | null {
    try {
        const row = db.prepare(`SELECT COUNT(*) AS count FROM ${table}`).get() as {
            count?: unknown;
        };
        return typeof row?.count === "number" ? row.count : null;
    } catch {
        return null;
    }
}

function expectedPiCacheVersion(
    specifier: string | null,
    latest: string | null,
    lookupTag: DoctorDeps["getLatestNpmVersion"],
): string | null {
    if (!specifier) return null;
    const spec = specifier.replace(/^npm:/, "").slice(PACKAGE_NAME.length + 1);
    if (isFullVersion(spec)) return spec;
    // A range or failed tag lookup supplies no single version to compare against.
    const version =
        !spec || spec === "latest"
            ? latest
            : isOpenCodePluginDistTag(spec)
              ? lookupTag(spec)
              : null;
    return version && isFullVersion(version) ? version : null;
}

interface PiCacheCandidate {
    root: string;
    path: string;
    version?: string;
}

function cacheSearchPaths(cwd: string): PiCacheCandidate[] {
    const home = process.env.HOME?.trim();
    const cacheHome = process.env.XDG_CACHE_HOME || join(home || homedir(), ".cache");
    const piCacheRoot = getPiCacheRoot();
    const xdgPi = join(cacheHome, "pi");
    const agent = getPiAgentConfigDir();
    const projectPi = join(cwd, ".pi");
    return [
        { root: piCacheRoot, path: join(piCacheRoot, "extensions") },
        { root: piCacheRoot, path: join(piCacheRoot, "packages") },
        { root: xdgPi, path: join(xdgPi, "extensions") },
        { root: xdgPi, path: join(xdgPi, "packages") },
        { root: agent, path: join(agent, "cache", "extensions") },
        { root: agent, path: join(agent, "npm", "node_modules", PACKAGE_NAME) },
        { root: projectPi, path: join(projectPi, "npm", "node_modules", PACKAGE_NAME) },
    ];
}

function findPiMagicContextCacheDirs(
    cwd: string,
    expectedVersion: string | null,
    force = false,
): { staleCaches: PiCacheCandidate[]; warnings: string[] } {
    const found = new Map<string, PiCacheCandidate>();
    const warnings = new Set<string>();
    const visit = (root: string, path: string, depth: number): void => {
        if (depth < 0) return;
        let stat: ReturnType<typeof lstatSync>;
        try {
            stat = lstatSync(path);
        } catch {
            return;
        }
        if (stat.isSymbolicLink()) {
            warnings.add(describeCacheClearRefusal(path, "linked"));
            return;
        }
        if (!stat.isDirectory()) return;

        const packageJson = join(path, "package.json");
        if (existsSync(packageJson)) {
            try {
                const pkg = JSON.parse(readFileSync(packageJson, "utf-8")) as {
                    name?: unknown;
                    version?: unknown;
                };
                const name = typeof pkg.name === "string" ? pkg.name : "";
                const version = typeof pkg.version === "string" ? pkg.version : undefined;
                if (name === PACKAGE_NAME) {
                    const order =
                        version && expectedVersion
                            ? compareSemverPrecedence(version, expectedVersion)
                            : null;
                    if (force || (order !== null && order < 0)) {
                        found.set(path, { root, path, version });
                    }
                }
            } catch {
                if (force && path.includes("pi-magic-context")) found.set(path, { root, path });
            }
        }

        let entries: string[] = [];
        try {
            entries = readdirSync(path);
        } catch {
            return;
        }
        for (const entry of entries) visit(root, join(path, entry), depth - 1);
    };

    for (const { root, path } of cacheSearchPaths(cwd)) {
        const check = checkCacheClearPath(root, path);
        if (check.allowed) visit(root, path, 5);
        else if (check.reason !== "missing") {
            warnings.add(describeCacheClearRefusal(check.path, check.reason));
        }
    }
    return { staleCaches: [...found.values()], warnings: [...warnings] };
}

/**
 * Fail every historian or dreamer model setting Pi reads that is not a
 * `provider/model` reference.
 */
function checkPiModelReferenceFormat(
    results: CheckResult[],
    config: ReturnType<typeof loadPiConfig>["config"],
): void {
    for (const ref of findMalformedModelReferences(config, "pi")) {
        add(results, "fail", formatMalformedModelReference(ref));
    }
}

/**
 * Check the historian and scheduled dreamer model chains against the models
 * Pi lists, using the same provider order as the runtime. In an empty chain,
 * report the configured references and their closest listed matches. In a
 * runnable chain, report the actual provider and model selected by lookup.
 */
function checkPiModelChains(
    results: CheckResult[],
    pi: PiBinaryInfo | null,
    config: ReturnType<typeof loadPiConfig>["config"],
    deps: DoctorDeps,
): void {
    const chains = runnablePiModelChains(config, "pi");
    if (chains.length === 0) return;
    const listed = pi ? deps.listPiModels(pi.path) : [];
    if (listed.length === 0) {
        add(
            results,
            "info",
            "Historian/dreamer model chains not checked: `pi --list-models` returned no models",
        );
        return;
    }
    const models = listed.flatMap((entry) => {
        const separator = entry.indexOf("/");
        return separator > 0
            ? [{ provider: entry.slice(0, separator), id: entry.slice(separator + 1) }]
            : [];
    });
    const registry = {
        find: (provider: string, id: string) =>
            models.find((model) => model.provider === provider && model.id === id),
        getAll: () => models,
    };
    const empty = findEmptyPiModelChains({ config, registry, harness: "pi" });
    for (const chain of empty) {
        add(
            results,
            chain.owner === "historian" ? "fail" : "warn",
            `Pi ${chain.owner === "historian" ? "historian" : `dreamer task ${chain.owner}`} has no model Pi lists, so it will not run: ${formatEmptyPiModelChain(chain)}`,
        );
    }
    const historian = chains.find((chain) => chain.owner === "historian");
    if (historian && !empty.some((chain) => chain.owner === "historian")) {
        const usable = historian.chain.flatMap((entry) => {
            const ref = typeof entry === "string" ? entry : entry.model;
            const model = findPiHostModel(ref, registry, "pi");
            return model ? [`${model.provider}/${model.id}`] : [];
        });
        add(results, "pass", `Pi historian model chain resolves: ${usable.join(", ")}`);
    }
}

async function runHealthChecks(options: {
    cwd: string;
    prompts: PromptIO;
    deps: DoctorDeps;
    quiet?: boolean;
    configMigrationWarnings?: readonly string[];
    force?: boolean;
    reportOwnership?: boolean;
    ownership: ReturnType<typeof readCliOwnAppState>;
}): Promise<HealthReport> {
    const results: CheckResult[] = [];
    const userConfigMigrationRefused = hasUserConfigLocationMigrationRefusal(
        options.configMigrationWarnings ?? [],
    );
    const repairPlan: RepairPlan = {
        addPackageEntry: false,
        writeUserConfig: false,
        clearCachePaths: [],
        reasoningAgeConfigPaths: [],
    };
    const self = options.deps.selfVersion();

    const pi = options.deps.detectPiBinary();
    if (pi && options.reportOwnership)
        reportOwnAppState("pi", options.ownership, options.prompts.log.info);
    const piVersion = pi ? options.deps.getPiVersion(pi.path) : null;
    if (!pi) add(results, "fail", "Pi binary not found on PATH or at ~/.pi/bin/pi");

    const latest = options.deps.getLatestNpmVersion();
    const latestCompare = latest ? compareSemver(self, latest) : null;
    if (latest && latestCompare === -1) {
        add(
            results,
            "warn",
            `Magic Context for Pi CLI v${self} is older than npm latest v${latest}`,
        );
    } else if (latest && latestCompare !== null) {
        add(
            results,
            "pass",
            `Magic Context for Pi CLI v${self} is current (npm latest v${latest})`,
        );
    } else if (latest) {
        add(results, "info", `Magic Context for Pi CLI version unknown; npm latest is v${latest}`);
    } else {
        add(results, "info", `Magic Context for Pi CLI v${self}; npm latest check unavailable`);
    }

    const settingsPath = getPiUserExtensionsPath();
    let packages: unknown[] = [];
    let piPluginInstalled = false;
    if (!existsSync(settingsPath)) {
        if (pi && options.ownership === "none") {
            add(
                results,
                "info",
                `${piVersion ? `Pi ${piVersion}` : "Pi"} found; Magic Context is not installed there (run setup to add it)`,
            );
        }
        repairPlan.addPackageEntry = options.ownership === "none";
    } else {
        const parsed = readJsonc(settingsPath);
        if (parsed.error) {
            add(results, "fail", `Could not parse Pi settings ${settingsPath}: ${parsed.error}`);
        } else {
            packages = packagesFrom(parsed.value);
            if (hasPiMagicContextPackage(packages)) {
                piPluginInstalled = true;
                add(results, "pass", `Pi settings found at ${settingsPath}`);
                add(results, "pass", `${PI_PACKAGE_SOURCE} is registered in packages[]`);
            } else {
                if (pi && options.ownership === "none") {
                    add(
                        results,
                        "info",
                        `${piVersion ? `Pi ${piVersion}` : "Pi"} found; Magic Context is not installed there (run setup to add it)`,
                    );
                }
                repairPlan.addPackageEntry = options.ownership === "none";
            }
        }
    }
    if (pi && piPluginInstalled) {
        if (piVersion === null) {
            add(results, "fail", `Pi CLI was found at ${pi.path} but could not be executed`);
        } else {
            add(results, "pass", `Pi ${piVersion} detected at ${pi.path}`);
        }
        const compare = compareSemver(piVersion, MIN_PI_VERSION);
        if (compare !== null && compare < 0) {
            add(
                results,
                "fail",
                `Pi ${piVersion} is older than required ${MIN_PI_VERSION}. Subagents (historian/dreamer) use the long-form \`--extension\` flag introduced in Pi 0.71.0; older versions hard-fail with "Unknown option". Run \`pi update\` (or \`npm install -g @earendil-works/pi-coding-agent@latest\`).`,
            );
        } else if (piVersion) {
            add(results, "pass", `Pi version meets minimum ${MIN_PI_VERSION} requirement`);
        }
    }

    const pluginDirs = piPluginInstalled ? piPluginDirCandidates(packages, options.cwd) : [];
    for (const finding of findPiTokenizerIssues(pluginDirs, {
        cwd: options.cwd,
        executablePath: pi?.path,
        harness: "pi",
    }))
        add(results, finding.status, finding.message);

    const userConfigPath = getPiUserConfigPath();
    const projectPath = projectConfigPath(options.cwd);
    for (const [label, path, required] of [
        ["user", userConfigPath, true],
        ["project", projectPath, false],
    ] as const) {
        if (!existsSync(path)) {
            if (required) {
                add(results, "warn", `No ${label} magic-context.jsonc found at ${path}`);
                if (userConfigMigrationRefused) {
                    add(
                        results,
                        "warn",
                        "Default config repair skipped because legacy Magic Context user config needs manual consolidation first",
                    );
                } else {
                    repairPlan.writeUserConfig = true;
                }
            } else {
                add(results, "info", `No project Magic Context config found at ${path}`);
            }
            continue;
        }
        const parsed = readMagicContextJsonc(path, label);
        if (!parsed.error && Object.hasOwn(parsed.value, "clear_reasoning_age")) {
            repairPlan.reasoningAgeConfigPaths.push(path);
            add(
                results,
                "warn",
                `${label} clear_reasoning_age is deprecated and ignored; doctor removes it`,
            );
        }
        if (parsed.error)
            add(results, "fail", `${label} magic-context.jsonc is invalid JSONC: ${parsed.error}`);
        else add(results, "pass", `${label} magic-context.jsonc is valid JSONC: ${path}`);
    }

    const loadedConfig = loadPiConfig({ cwd: options.cwd });
    add(
        results,
        "info",
        await rerankConfigSummary(
            loadedConfig.config.rerank,
            options.cwd,
            loadedConfig.config.subc?.connection_file,
        ),
    );
    if (loadedConfig.warnings.length > 0) {
        for (const warning of loadedConfig.warnings.slice(0, 4)) add(results, "warn", warning);
        if (loadedConfig.warnings.length > 4) {
            add(
                results,
                "warn",
                `... and ${loadedConfig.warnings.length - 4} more config warning(s)`,
            );
        }
    } else {
        add(results, "pass", "Pi Magic Context config loads successfully");
    }

    // Warn when a reasoning model is configured for historian on a provider
    // known to apply bad default reasoning_effort values (currently GitHub Copilot).
    // Without an explicit `thinking_level`, Pi leaves the level unset and Copilot
    // injects "minimal" — which it then rejects with a 400 error.
    // Per-harness config shape: Pi's historian model resolution reads only the
    // pi harness block, so the Copilot check must look there too. Entries may be
    // strings or { model, thinking_level } objects.
    const piHistorian = loadedConfig.config.historian?.pi;
    const piHistorianEntry = piHistorian?.model;
    const historianModel = (
        typeof piHistorianEntry === "string" ? piHistorianEntry : (piHistorianEntry?.model ?? "")
    ).trim();
    const historianThinkingLevel =
        (typeof piHistorianEntry === "object" && piHistorianEntry !== null
            ? piHistorianEntry.thinking_level
            : undefined) ?? piHistorian?.thinking_level;
    if (historianModel.startsWith("github-copilot/") && !historianThinkingLevel) {
        add(
            results,
            "warn",
            `historian.model "${historianModel}" is a GitHub Copilot reasoning model but ` +
                `historian.thinking_level is not set. GitHub Copilot may apply a bad ` +
                `default reasoning_effort that it then rejects (400 error). ` +
                `Set historian.thinking_level to "medium" (or "off" to disable thinking) ` +
                `in your magic-context.jsonc.`,
        );
    } else if (historianModel.startsWith("github-copilot/") && historianThinkingLevel) {
        add(
            results,
            "pass",
            `historian.model "${historianModel}" has thinking_level "${historianThinkingLevel}" configured`,
        );
    }

    if (piPluginInstalled) checkPiModelChains(results, pi, loadedConfig.config, options.deps);
    checkPiModelReferenceFormat(results, loadedConfig.config);

    const storage = getMagicContextStorageResolution();
    const storageDir = storage.path;
    const dbPath = join(storageDir, "context.db");
    if (isMagicContextStorageOutsideEngram(storageDir)) {
        add(
            results,
            "warn",
            `Magic Context storage is at ${storageDir}, outside the folder Engram backs up (~/.local/share/cortexkit/magic-context). It is not included in CortexKit backups.`,
        );
    }
    add(results, "info", `Shared storage: ${storageDir} (source: ${storage.source})`);
    const existedBeforeOpen = existsSync(dbPath);
    if (existedBeforeOpen) add(results, "pass", `Shared context DB exists at ${dbPath}`);
    else
        add(
            results,
            "warn",
            describeUncopiedLegacyStore(dbPath) ??
                `Shared context DB not found yet at ${dbPath}; runtime will create it`,
        );

    if (existedBeforeOpen) {
        let db: ContextDatabase | null = null;
        try {
            // Doctor must observe the installed runtime's schema without migrating it.
            // The existing-only readonly helper applies the schema fence before queries.
            db = options.deps.openExistingContextDatabase(dbPath, { readonly: true });
            if (!db) {
                add(results, "fail", `Shared context DB no longer exists at ${dbPath}`);
            } else {
                add(results, "pass", "Opened the shared DB read-only with a supported schema");
                // Stable storage-version probe: live DB schema vs this binary's fence.
                const storageVersions = readStorageVersions(db);
                add(results, "info", formatStorageVersions(storageVersions));
                const fenceCheck = checkLiveStorageVersionFence(db, storageVersions, storageDir);
                add(results, fenceCheck.alarm ? "fail" : "info", fenceCheck.message);

                const integrity = db.prepare("PRAGMA integrity_check").get() as {
                    integrity_check?: unknown;
                };
                if (integrity?.integrity_check === "ok")
                    add(results, "pass", "SQLite integrity_check: ok");
                else
                    add(
                        results,
                        "fail",
                        `SQLite integrity_check: ${String(integrity?.integrity_check ?? "unknown")}\n${formatDatabaseRepairGuidance(dbPath)}`,
                    );

                const counts = ROW_COUNT_TABLES.map(
                    (table) => `${table}=${countTable(db as ContextDatabase, table) ?? "n/a"}`,
                ).join(", ");
                add(results, "info", `Shared DB row counts: ${counts}`);
                for (const stall of listShadowBackfillStalls(db)) {
                    add(results, "warn", formatShadowBackfillStall(stall));
                }
                const tickFailure = getDreamerTickFailure(db);
                if (tickFailure) add(results, "warn", formatDreamerTickFailure(tickFailure));
                else add(results, "pass", "Background maintenance completed its last pass");
            }
        } catch (error) {
            if (error instanceof UnsupportedSchemaVersionError) {
                add(
                    results,
                    "fail",
                    checkStorageVersionFence({
                        context_db_schema_version: error.persistedVersion,
                        plugin_supported_version: error.supportedVersion,
                    }).message,
                );
            } else {
                add(
                    results,
                    "fail",
                    `Could not open shared context DB: ${error instanceof Error ? error.message : String(error)}\n${formatDatabaseRepairGuidance(dbPath)}`,
                );
            }
        } finally {
            db?.close();
        }
    }

    // Read user config (tokens expand) and project config (tokens stay literal —
    // secret boundary) separately so we can apply the same redirect-drop the
    // runtime loader does: if the PROJECT redirects embedding.endpoint without its
    // own api_key, the inherited USER api_key must NOT be merged in (it would be
    // sent to the repo-chosen endpoint — exfiltration).
    const userRaw = readConfigForEmbedding(userConfigPath, false);
    const projectRaw = readConfigForEmbedding(projectPath, true);
    if (projectRaw) {
        // Strip project-config fields that must never come from a repo (agent
        // prompts, sqlite.*, etc.) before they can influence the probe.
        stripUnsafeProjectConfigFields(projectRaw);
    }
    const mergedEmbedding: Record<string, unknown> = {};
    for (const config of [userRaw, projectRaw]) {
        const embedding = config?.embedding;
        if (embedding && typeof embedding === "object" && !Array.isArray(embedding)) {
            for (const key of Object.keys(embedding)) {
                if (isPrototypePollutionKey(key)) continue;
                Object.defineProperty(mergedEmbedding, key, {
                    value: (embedding as Record<string, unknown>)[key],
                    enumerable: true,
                    configurable: true,
                    writable: true,
                });
            }
        }
    }
    // Drop the inherited user api_key if the project redirected the endpoint.
    if (projectRaw) {
        dropInheritedEmbeddingKeyOnRedirect(
            projectRaw,
            { embedding: mergedEmbedding },
            userRaw ?? undefined,
        );
    }
    if (mergedEmbedding.provider === "synapse") {
        const subc = loadedConfig.config.subc;
        const model =
            typeof mergedEmbedding.model === "string" ? mergedEmbedding.model.trim() : undefined;
        if (!subc) {
            add(results, "fail", "Embedding provider is synapse but the subc block is missing");
        } else {
            try {
                const metadata = await SynapseEmbeddingProvider.discover({
                    connectionFile: subc.connection_file,
                    projectRoot: options.cwd,
                    session: "doctor:pi",
                    model,
                });
                add(
                    results,
                    "pass",
                    `Embedding provider: synapse — ${sanitizeDiagnosticText(
                        formatSynapseLaneDescriptor(toSynapseLaneDescriptor(metadata)),
                    )}`,
                );
            } catch (error) {
                add(
                    results,
                    "fail",
                    `Synapse embedding lane unavailable: ${sanitizeDiagnosticText(
                        error instanceof Error ? error.message : String(error),
                    )}`,
                );
            }
        }
    } else if (mergedEmbedding.provider === "openai-compatible") {
        const endpoint =
            typeof mergedEmbedding.endpoint === "string" ? mergedEmbedding.endpoint.trim() : "";
        const model = typeof mergedEmbedding.model === "string" ? mergedEmbedding.model.trim() : "";
        const apiKey =
            typeof mergedEmbedding.api_key === "string" ? mergedEmbedding.api_key : undefined;
        const inputType =
            typeof mergedEmbedding.input_type === "string"
                ? mergedEmbedding.input_type.trim()
                : undefined;
        const truncateMode =
            typeof mergedEmbedding.truncate === "string"
                ? mergedEmbedding.truncate.trim()
                : undefined;
        // Probe the same vector space the runtime embeds into.
        const dimensions =
            typeof mergedEmbedding.dimensions === "number" ? mergedEmbedding.dimensions : undefined;
        if (!endpoint || !model) {
            add(
                results,
                "fail",
                "Embedding provider is openai-compatible but endpoint/model is missing",
            );
        } else {
            try {
                const outcome = await options.deps.probeEmbeddingEndpoint({
                    endpoint,
                    model,
                    apiKey,
                    ...(inputType ? { inputType } : {}),
                    ...(truncateMode ? { truncate: truncateMode } : {}),
                    ...(dimensions !== undefined ? { dimensions } : {}),
                    timeoutMs: 10_000,
                });
                const classified = classifyEmbeddingOutcome(outcome);
                add(results, classified.status, classified.message);
            } catch (error) {
                add(
                    results,
                    "fail",
                    `Embedding probe threw: ${sanitizeDiagnosticText(error instanceof Error ? error.message : String(error))}`,
                );
            }
        }
    } else if (loadedConfig.config.embedding.provider === "off") {
        add(results, "info", "Embedding provider disabled");
    } else if (piPluginInstalled) {
        // Local (default) provider: verify the native ONNX runtime and the
        // persistence-capable Node WASM fallback. Resolution starts from the
        // installed plugin dir and stays silent when no tree can be inspected.
        let runtimeReported = false;
        let firstFallback: ReturnType<typeof checkLocalEmbeddingRuntimeByResolution> | null = null;
        const brokenWarnings: string[] = [];
        let runtimeUnverifiedReason = "no installed plugin tree found to inspect";
        for (const pluginDir of pluginDirs) {
            const runtime = checkLocalEmbeddingRuntimeByResolution(
                pluginDir,
                process.platform,
                process.arch,
                loadedConfig.config.embedding.provider === "local"
                    ? loadedConfig.config.embedding.local_runtime
                    : "auto",
                // Pi runs extensions under Node even when the CLI itself was launched by Bun.
                { isBun: false, isElectron: false },
            );
            if (runtime.state === "wasm-selected") {
                add(results, "warn", formatLocalEmbeddingRuntimeWasmSelected(runtime));
                runtimeReported = true;
                break;
            }
            if (runtime.state === "ok") {
                add(
                    results,
                    "pass",
                    `Embedding provider: ${loadedConfig.config.embedding.provider} (native runtime selected and OK)`,
                );
                runtimeReported = true;
                break;
            }
            if (runtime.state === "wasm-fallback") {
                // Remember the best degraded candidate but keep probing: a WASM
                // fallback in an earlier tree must not mask a later native-capable
                // install.
                firstFallback ??= runtime;
                continue;
            }
            if (isLocalEmbeddingRuntimeBroken(runtime)) {
                // Keep probing: an earlier broken candidate (e.g. a stale local
                // dev-path tree) must not mask a healthy managed install.
                brokenWarnings.push(
                    `${formatLocalEmbeddingRuntimeDoctorWarning(runtime)} Candidate: ${pluginDir}`,
                );
                continue;
            }
            if (runtime.state === "unknown") runtimeUnverifiedReason = runtime.reason;
        }
        if (!runtimeReported) {
            if (firstFallback) {
                add(results, "warn", formatLocalEmbeddingRuntimeWasmFallback(firstFallback));
            } else if (brokenWarnings.length > 0) {
                for (const warning of brokenWarnings) add(results, "warn", warning);
            } else {
                add(
                    results,
                    "warn",
                    `Embedding provider ${loadedConfig.config.embedding.provider}: selected runtime unverified (${runtimeUnverifiedReason})`,
                );
            }
        }
    }

    if (piPluginInstalled) {
        // Conflict detection — Pi doesn't have known competing context-management
        // extensions today, but we still check for self-conflicts that the user
        // can hit (e.g. accidentally registering both an npm entry AND a local
        // dev-path entry, which causes duplicate plugin loading).
        const piEntries = packages
            .filter(isConfiguredPiMagicContextEntry)
            .map(describePiPackageEntry);
        if (piEntries.length > 1) {
            add(
                results,
                "fail",
                `Multiple magic-context entries in Pi packages[] — this loads the plugin twice: ${piEntries.join(", ")}`,
            );
        } else {
            add(results, "pass", "No conflicting magic-context entries in Pi packages[]");
        }

        const otherExtensions = packages
            .filter((entry) => !isConfiguredPiMagicContextEntry(entry))
            .map(describePiPackageEntry);
        if (otherExtensions.length > 0) {
            add(results, "info", `Other Pi extensions registered: ${otherExtensions.join(", ")}`);
        } else {
            add(results, "info", "No other Pi extensions listed in settings.json");
        }

        const configuredEntry = packages.find(isPiMagicContextPackageEntry);
        const configuredSpecifier = getPiMagicContextPackageSpecifier(configuredEntry);
        const expectedPluginVersion = expectedPiCacheVersion(
            configuredSpecifier,
            latest,
            options.deps.getLatestNpmVersion,
        );
        const { staleCaches, warnings } = findPiMagicContextCacheDirs(
            options.cwd,
            expectedPluginVersion,
            options.force === true,
        );
        for (const warning of warnings) add(results, "warn", warning);
        if (!expectedPluginVersion && !options.force) {
            add(
                results,
                "warn",
                "Pi extension cache version check unavailable; preserving cached packages. Use doctor --force to clear them.",
            );
        } else if (staleCaches.length > 0) {
            repairPlan.clearCachePaths = staleCaches;
            add(
                results,
                "warn",
                `${options.force ? "Pi extension cache selected for clearing" : "Stale Pi extension cache found"}: ${staleCaches.map((entry) => `${entry.path}${entry.version ? ` (v${entry.version})` : ""}`).join(", ")}`,
            );
        } else if (warnings.length === 0) {
            add(results, "pass", "Pi extension cache clean (no stale cached package found)");
        }

        const logFiles = inspectMagicContextLogs("pi");
        if (pi) {
            for (const result of checkHostSqliteRuntimes([
                { harness: "pi", binaryPath: pi.path, files: logFiles },
            ])) {
                add(results, result.status, result.message);
            }
        }
        const existingLogFiles = logFiles.filter((file) => file.exists);
        if (existingLogFiles.length === 0) {
            add(
                results,
                "info",
                `No plugin log file yet; checked: ${logFiles.map((file) => file.path).join(", ")}`,
            );
        } else {
            for (const file of existingLogFiles) {
                add(results, "info", `Log file read: ${formatLogFileInspection(file)}`);
            }
            // Sanitize before printing — a raw log line can carry a secret/path the
            // user then pastes into a public issue.
            const lastLine = readLogLines(existingLogFiles).at(-1);
            add(
                results,
                "info",
                `Last plugin log line: ${lastLine ? sanitizeDiagnosticText(lastLine) : "<empty log>"}`,
            );
        }
    }

    // Historian dumps: current plugins write one temp subdirectory per session;
    // plugins up to 0.49.57 wrote them into project directories, and plugins
    // before 0.18 directly into the temp historian dir. All three are listed so
    // users with old dumps still find them.
    const diagnosticsForDumps = await collectDiagnostics(options.cwd);
    const sessionDumps = diagnosticsForDumps.historianDumps.sessionDumps;
    if (sessionDumps.count > 0) {
        add(
            results,
            "warn",
            `Historian debug dumps: ${sessionDumps.count} file(s) across ${sessionDumps.sessionCount} session(s) in ${sessionDumps.dir}`,
        );
        for (const session of sessionDumps.sessions) {
            add(results, "info", `  [${session.sessionId}] ${session.count} file(s)`);
            for (const dump of session.recent.slice(0, 3)) {
                const age = dump.ageMinutes;
                const ageStr = age < 60 ? `${age}m ago` : `${Math.round(age / 60)}h ago`;
                add(results, "info", `    ${dump.name} (${ageStr})`);
            }
            if (session.count > 3) {
                add(results, "info", `    ... and ${session.count - 3} more`);
            }
        }
        if (sessionDumps.sessionCount > sessionDumps.sessions.length) {
            add(
                results,
                "info",
                `  ... and ${sessionDumps.sessionCount - sessionDumps.sessions.length} more session(s)`,
            );
        }
    }
    const dumpBuckets = diagnosticsForDumps.historianDumps.byProject;
    if (dumpBuckets.length > 0) {
        const totalCount = dumpBuckets.reduce((sum, b) => sum + b.count, 0);
        add(
            results,
            "warn",
            `Historian debug dumps from older plugins in project directories: ${totalCount} file(s) across ${dumpBuckets.length} project(s)`,
        );
        for (const bucket of dumpBuckets) {
            add(results, "info", `  [${bucket.directory}] ${bucket.count} file(s)`);
            for (const dump of bucket.recent.slice(0, 3)) {
                const age = dump.ageMinutes;
                const ageStr = age < 60 ? `${age}m ago` : `${Math.round(age / 60)}h ago`;
                add(results, "info", `    ${dump.name} (${ageStr})`);
            }
            if (bucket.count > 3) {
                add(results, "info", `    ... and ${bucket.count - 3} more`);
            }
        }
    }
    const legacyDumps = diagnosticsForDumps.historianDumps.legacyDumps;
    if (legacyDumps.count > 0) {
        add(
            results,
            "info",
            `Legacy historian dumps (pre-v0.18.x): ${legacyDumps.count} file(s) in ${legacyDumps.dir}`,
        );
    }

    if (!options.quiet) {
        for (const result of results) printResult(options.prompts, result);
    }

    return { results, repairPlan, ...summarize(results) };
}

function writeDefaultMagicContextConfig(path: string): void {
    // Only the editor schema reference: writing every schema default explicitly
    // would pin those values, so later default changes would never take effect.
    const config = {
        $schema:
            "https://raw.githubusercontent.com/cortexkit/magic-context/master/assets/magic-context.schema.json",
    };
    writeFileAtomic(path, `${stringifyJsonc(config, null, 2)}\n`, { ownerOnly: true });
}

function cacheHolderName(command: string | null): string {
    const [executable, script] = command?.replaceAll("\u0000", " ").trim().split(/\s+/, 2) ?? [];
    if (classifyProcessKind(command) === "Pi") {
        return piHarnessKindFromExecutable(executable) === "omp" ||
            piHarnessKindFromExecutable(script) === "omp" ||
            script?.includes("/@oh-my-pi/")
            ? "Oh My Pi"
            : "Pi";
    }
    // Report an executable name, never the command line (which can hold credentials).
    const name = basename(executable?.replaceAll("\\", "/") ?? "");
    return /^[\w.-]+$/.test(name) ? name : "process";
}

function piCacheClearBlocker(paths: string[], deps: DoctorDeps): string | undefined {
    const cache = deps.probeCacheUse({ files: [], directories: paths });
    if (cache.status === "unknown") return cache.reason;
    if (cache.status === "in_use") {
        const holders = cache.pids.map(
            (pid) => `${cacheHolderName(deps.readProcessCommand(pid))} (PID ${pid})`,
        );
        return `cache files are in use by ${holders.join(", ")}`;
    }

    // Loaded extension files need not stay open, but Magic Context keeps the
    // database open until Pi exits. OpenCode also uses this database, but it
    // does not load the Pi cache.
    const db = join(getMagicContextStorageDir(), "context.db");
    const use = deps.probeCacheUse({ files: [db, `${db}-wal`, `${db}-shm`], directories: [] });
    if (use.status === "unknown") return use.reason;
    if (use.status === "free") return undefined;
    const holders: string[] = [];
    for (const pid of use.pids) {
        const command = deps.readProcessCommand(pid);
        if (!command?.trim()) return `could not identify shared database holder (PID ${pid})`;
        if (classifyProcessKind(command) === "Pi") {
            holders.push(`${cacheHolderName(command)} (PID ${pid})`);
        }
    }
    if (holders.length) return `shared database is in use by ${holders.join(", ")}`;
}

function repair(
    plan: RepairPlan,
    prompts: PromptIO,
    deps: DoctorDeps,
): { fixed: number; cacheBlocked: boolean } {
    let fixed = 0;
    for (const path of plan.reasoningAgeConfigPaths) {
        const content = readFileSync(path, "utf8");
        const parsed = readJsonc(path);
        if (parsed.error) continue;
        const messages = removeDeprecatedReasoningAge(parsed.value);
        if (messages.length === 0) continue;
        writeFileAtomic(path, removeJsoncValue(content, ["clear_reasoning_age"]), {
            ownerOnly: true,
        });
        for (const message of messages) prompts.log.success(message);
        fixed++;
    }
    if (plan.addPackageEntry) {
        const settingsPath = getPiUserExtensionsPath();
        try {
            const added = writePiSettingsPackage(settingsPath);
            prompts.log.success(
                added
                    ? `Added ${PI_PACKAGE_SOURCE} to ${settingsPath}`
                    : `${PI_PACKAGE_SOURCE} already present in ${settingsPath}`,
            );
            fixed += added ? 1 : 0;
        } catch (error) {
            console.error(
                `FAIL Could not update ${settingsPath}: ${error instanceof Error ? error.message : String(error)}`,
            );
        }
    }

    if (plan.writeUserConfig) {
        const configPath = getPiUserConfigPath();
        if (!existsSync(configPath)) {
            try {
                writeDefaultMagicContextConfig(configPath);
                prompts.log.success(`Wrote default Magic Context config to ${configPath}`);
                fixed += 1;
            } catch (error) {
                console.error(
                    `FAIL Could not write ${configPath}: ${error instanceof Error ? error.message : String(error)}`,
                );
            }
        }
    }

    if (plan.clearCachePaths.length === 0) return { fixed, cacheBlocked: false };
    const blocker = piCacheClearBlocker(
        plan.clearCachePaths.map(({ path }) => path),
        deps,
    );
    if (blocker !== undefined) {
        prompts.log.warn(
            `Pi extension cache was not cleared: ${blocker}. Quit Pi or Oh My Pi and rerun doctor.`,
        );
        return { fixed, cacheBlocked: true };
    }

    for (const { root, path } of plan.clearCachePaths) {
        const check = checkCacheClearPath(root, path);
        if (!check.allowed) {
            prompts.log.warn(describeCacheClearRefusal(path, check.reason));
            continue;
        }
        try {
            rmSync(check.path, { recursive: true, force: true });
            prompts.log.success(`Cleared Pi extension cache: ${path}`);
            fixed += 1;
        } catch (error) {
            console.error(
                `FAIL Could not clear ${path}: ${error instanceof Error ? error.message : String(error)}`,
            );
        }
    }

    return { fixed, cacheBlocked: false };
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
        try {
            const report = await options.deps.collectDiagnostics(options.cwd);
            const outputPath = isAbsolute(options.reportPath)
                ? options.reportPath
                : join(options.cwd, options.reportPath);
            const bundled = await bundleIssueReport(
                report,
                "Generated non-interactively by `doctor --issue --report`.",
                "Magic Context diagnostic report",
                { cwd: options.cwd, now: options.deps.now(), outputPath },
            );
            options.prompts.log.info(`Report written to ${bundled.path}`);
            return 0;
        } catch (error) {
            console.error(error instanceof Error ? error.message : String(error));
            return 1;
        }
    }

    options.prompts.intro("Magic Context for Pi Issue Report");
    const title = await options.prompts.text("Issue title", {
        placeholder: "Short summary of the Pi problem",
        validate: (value) => (value.trim() ? undefined : "Title is required"),
    });
    const description = await options.prompts.text("Issue description", {
        placeholder: "Describe what happened, what you expected, and repro steps",
        validate: (value) => (value.trim() ? undefined : "Description is required"),
    });

    const spinner = options.prompts.spinner();
    spinner.start("Collecting sanitized Pi diagnostics");
    try {
        const report = await options.deps.collectDiagnostics(options.cwd);
        spinner.stop("Diagnostics collected");

        let sessionFilter: string | null = null;
        if (report.recentSessions.length > 1) {
            const choice = await options.prompts.selectOne(
                "Which Pi session is this issue about? (filters log lines from other sessions)",
                [
                    ...report.recentSessions.map((session, index) => ({
                        label: `${session.directory} — ${session.sessionId}${index === 0 ? " (most recent)" : ""}`,
                        value: session.sessionId,
                    })),
                    {
                        label: "All sessions (no filtering)",
                        value: "__all__",
                    },
                ],
            );
            sessionFilter = choice === "__all__" ? null : choice;
        }

        spinner.start("Bundling Pi issue report");
        const bundled = await bundleIssueReport(report, description, title, {
            cwd: options.cwd,
            now: options.deps.now(),
            sessionFilter,
        });
        spinner.stop(
            bundled.fullPath
                ? `Report written to ${bundled.path}; full bundle at ${bundled.fullPath}`
                : `Report written to ${bundled.path}`,
        );

        const shouldSubmit = await options.prompts.confirm(
            "Submit this issue on GitHub now?",
            false,
        );
        if (shouldSubmit) {
            const result = submitGithubIssue(`[pi] ${title}`, bundled.path, (args) =>
                runGhCommandWithDeps(options.deps, args),
            );
            if (result.ok) {
                options.prompts.log.success(result.output);
                if (bundled.fullPath) {
                    options.prompts.log.info(
                        `Full diagnostics bundle available to drag onto the issue: ${bundled.fullPath}`,
                    );
                }
                options.prompts.outro("Issue submitted — thanks for the report!");
                return 0;
            }
            options.prompts.log.warn(
                formatGithubIssueFallback(result, bundled.fullPath ?? bundled.path),
            );
        }

        console.log(bundled.bodyMarkdown);
        options.prompts.log.info(
            `Open https://github.com/cortexkit/magic-context/issues/new and drag ${bundled.fullPath ?? bundled.path} into the issue`,
        );
        options.prompts.outro("Issue report ready");
        return 0;
    } catch (error) {
        spinner.stop("Diagnostic collection failed");
        console.error(error instanceof Error ? error.message : String(error));
        options.prompts.outro("Issue report failed");
        return 1;
    }
}

export async function runDoctor(options: RunDoctorOptions = {}): Promise<number> {
    const deps = depsFrom(options);
    const prompts = options.prompts ?? deps.prompts;
    const cwd = options.cwd ?? process.cwd();

    if (options.help) {
        printDoctorHelp();
        return 0;
    }

    const configMigrationWarnings = migrateConfigLocationsForCli(cwd, prompts.log);

    if (options.issue) {
        return runIssueFlow({ cwd, prompts, deps, reportPath: options.report });
    }

    let v22Db: ReturnType<typeof openExistingContextDatabase> = null;
    const v22Result = await runV22BackfillCommands(
        {
            name: "Pi",
            openDatabase: (readonly = true) => {
                const dbPath = join(getMagicContextStorageDir(), "context.db");
                v22Db = readonly
                    ? openExistingContextDatabase(dbPath, { readonly: true })
                    : openExistingContextDatabaseForMutation(dbPath);
                return v22Db;
            },
            closeDatabase: () => {
                v22Db?.close();
                v22Db = null;
            },
            log: prompts.log,
        },
        options,
    );
    if (v22Result.handled) {
        return v22Result.exitCode;
    }

    prompts.intro("Magic Context for Pi Doctor");
    const ownership = readCliOwnAppState("pi");
    const first = await runHealthChecks({
        cwd,
        prompts,
        deps,
        configMigrationWarnings,
        force: options.force,
        reportOwnership: true,
        ownership,
    });
    console.log("");
    prompts.log.message(`Summary: PASS ${first.pass} / WARN ${first.warn} / FAIL ${first.fail}`);

    if (options.fix || options.force) {
        const { fixed, cacheBlocked } = repair(first.repairPlan, prompts, deps);
        console.log("");
        prompts.log.message(
            `Repair attempted; ${fixed} item(s) changed. Re-running health checks.`,
        );
        const second = await runHealthChecks({
            cwd,
            prompts,
            deps,
            configMigrationWarnings,
            force: false,
            ownership,
        });
        console.log("");
        prompts.log.message(
            `Summary: PASS ${second.pass} / WARN ${second.warn} / FAIL ${second.fail}`,
        );
        const failed = second.fail > 0 || cacheBlocked;
        prompts.outro(
            failed ? "Doctor found issues that need manual attention" : "Doctor repair complete",
        );
        return failed ? 1 : 0;
    }

    prompts.outro(first.fail > 0 ? "Doctor found failures" : "Doctor complete");
    return first.fail > 0 ? 1 : 0;
}

function valueAfter(args: string[], flag: string): string | null {
    const index = args.indexOf(flag);
    if (index === -1) return null;
    // Reject a flag-shaped value: `--rekey-v22-dir-identity --force` must NOT
    // consume `--force` as the project path. Returning null drops the option
    // (parseDoctorArgs gates on `!== null`) so the doctor proceeds normally
    // instead of rekeying against a bogus `dir:<hash of cwd/--force>` identity.
    const next = args[index + 1];
    if (next === undefined || next.startsWith("--")) return null;
    return next;
}

export function parseDoctorArgs(args: string[]): RunDoctorOptions {
    const rekeyV22DirIdentity = valueAfter(args, "--rekey-v22-dir-identity");
    const report = valueAfter(args, "--report");
    return {
        force: args.includes("--force"),
        fix: args.includes("--fix"),
        issue: args.includes("--issue") || report !== null,
        ...(report !== null ? { report } : {}),
        help: args.includes("--help") || args.includes("-h"),
        checkV22Backfill: args.includes("--check-v22-backfill"),
        retryV22Backfill: args.includes("--retry-v22-backfill"),
        ...(rekeyV22DirIdentity !== null ? { rekeyV22DirIdentity } : {}),
    };
}

export function doctor(args: string[] = []): Promise<number> {
    return runDoctor(parseDoctorArgs(args));
}
