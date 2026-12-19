import { execFileSync, execSync } from "node:child_process";
import { extname } from "node:path";
import {
    type OpenCodeHostGeneration,
    type OpenCodeStoreGeneration,
    openCodeHostGenerationFromVersion,
} from "@magic-context/core/shared/opencode-db-path";
import type { OpenCodeInstallation } from "./opencode-detect";

export interface OpenCodeCommandInvocation {
    command: string;
    args: string[];
    env?: Record<string, string>;
    windowsVerbatimArguments?: true;
}

const OPENCODE_BINARY_ENV = "MAGIC_CONTEXT_OPENCODE_BINARY";

export function getOpenCodeCommandInvocation(
    binary: string,
    args: string[],
): OpenCodeCommandInvocation {
    const extension = extname(binary).toLowerCase();
    if (extension !== ".cmd" && extension !== ".bat") {
        return { command: binary, args };
    }

    const command = process.env.ComSpec?.trim() || process.env.COMSPEC?.trim() || "cmd.exe";
    // cmd.exe needs the /c payload as one outer-quoted command string. Pass the
    // binary through the child environment so percent signs in a valid path are
    // not treated as another variable expansion. Current callers only supply the
    // fixed `--version` and `models` arguments.
    const commandLine = [`%${OPENCODE_BINARY_ENV}%`, ...args].map((part) => `"${part}"`).join(" ");
    return {
        command,
        args: ["/d", "/s", "/v:off", "/c", `"${commandLine}"`],
        env: { [OPENCODE_BINARY_ENV]: binary },
        windowsVerbatimArguments: true,
    };
}

/**
 * Run `opencode <args>`. If a `binary` path is given (an absolute path resolved
 * for a stock `~/.opencode/bin` install or a version-manager shim that is not on
 * PATH), invoke that exact path; otherwise fall back to a bare
 * `opencode` on PATH.
 */
function runOpenCode(args: string[], binary?: string | null, timeoutMs?: number): string | null {
    try {
        const options = {
            stdio: "pipe" as const,
            windowsHide: true,
            ...(timeoutMs ? { timeout: timeoutMs } : {}),
        };
        if (binary) {
            const invocation = getOpenCodeCommandInvocation(binary, args);
            return execFileSync(invocation.command, invocation.args, {
                ...options,
                ...(invocation.env ? { env: { ...process.env, ...invocation.env } } : {}),
                ...(invocation.windowsVerbatimArguments ? { windowsVerbatimArguments: true } : {}),
            })
                .toString()
                .trim();
        }
        return execSync(`opencode ${args.join(" ")}`, options)
            .toString()
            .trim();
    } catch {
        return null;
    }
}

/**
 * Version probes must be bounded because a broken shim can wait forever. The
 * doctor probes every detected install, so a per-process timeout is important.
 */
export const OPENCODE_VERSION_PROBE_TIMEOUT_MS = 2_000;

export function getOpenCodeVersion(
    binary?: string | null,
    // Tests that only verify shim/binary invocation pass a generous budget: a
    // shell spawn under a loaded host can exceed the production probe timeout,
    // and the timeout itself has its own dedicated test.
    timeoutMs: number = OPENCODE_VERSION_PROBE_TIMEOUT_MS,
): string | null {
    return runOpenCode(["--version"], binary, timeoutMs);
}

export interface OpenCodeInstallationReport extends OpenCodeInstallation {
    version: string;
    active: boolean;
}

export interface DescribeOpenCodeInstallationsDeps {
    /** Version probe used for CLI installs; defaults to the real OpenCode command. */
    getVersion?: (binary: string) => string | null;
}

/** Probe versions for all detected installs, retaining the detection order. */
export function describeOpenCodeInstallations(
    installations: OpenCodeInstallation[],
    deps: DescribeOpenCodeInstallationsDeps = {},
): OpenCodeInstallationReport[] {
    const getVersion = deps.getVersion ?? getOpenCodeVersion;
    return installations.map((installation, index) => ({
        ...installation,
        version:
            installation.kind === "cli" ? (getVersion(installation.path) ?? "unknown") : "unknown",
        active: index === 0,
    }));
}

/**
 * Pick the install whose store checks should drive OpenCode 2 advice.
 *
 * The active install is whichever binary PATH resolves first, which is the right
 * one for plugin registration. It is not always the host the user runs: OpenChamber
 * bundles its own OpenCode 2 CLI, and an OpenCode 1 left on PATH shares the same
 * data directory with it. Store-conversion checks answered for OpenCode 1 in that
 * case describe a host that is not the one converting the store, so they are asked
 * of the first OpenCode 2 CLI that was found instead.
 *
 * Returns the active install when it is already OpenCode 2, when it reported no
 * version (Desktop), or when no OpenCode 2 CLI was found. `shadowed` is true only
 * when a different install was picked.
 */
export function selectOpenCodeStoreHost(
    reports: readonly OpenCodeInstallationReport[],
    generationOf: (version: string) => "v1" | "v2",
): { host: OpenCodeInstallationReport; shadowed: boolean } | null {
    const active = reports[0];
    if (!active) return null;
    const hasVersion = (report: OpenCodeInstallationReport) => /\d/.test(report.version);
    if (!hasVersion(active) || generationOf(active.version) === "v2") {
        return { host: active, shadowed: false };
    }
    const v2 = reports.find(
        (report) =>
            report.kind === "cli" && hasVersion(report) && generationOf(report.version) === "v2",
    );
    return v2 ? { host: v2, shadowed: true } : { host: active, shadowed: false };
}

/**
 * How the OpenCode host generation of a doctor run was decided. Every field but
 * `host` is a version or a fixed word, so the issue report can carry it through
 * its privacy filter and render the same sentence the terminal shows.
 */
export interface OpenCodeHostSummary {
    generation: OpenCodeHostGeneration;
    /**
     * `cli`: a CLI's reported version (the store host from `selectOpenCodeStoreHost`).
     * `store`: no usable version, so the schema of the OpenCode store on disk decided.
     * `guess`: neither a version nor a recognisable store; OpenCode 1 is assumed.
     */
    source: "cli" | "store" | "guess";
    /** The version the deciding CLI reported; null unless `source` is `cli`. */
    version: string | null;
    /** The version of the CLI PATH finds first, when a different CLI decided. */
    shadowedVersion: string | null;
    /**
     * Why no version decided: OpenCode Desktop (it ships no CLI to ask), a CLI
     * that did not report one, or no install at all. Null when a CLI decided.
     */
    noVersion: "desktop" | "cli" | "none" | null;
}

export interface OpenCodeHostChoice extends OpenCodeHostSummary {
    /** The CLI whose version decided; null when the store or the guess decided. */
    host: OpenCodeInstallationReport | null;
}

/** OpenChamber's bundled CLI prints "opencode v2.0.16" rather than "2.0.16". */
export function openCodeVersionLabel(version: string): string {
    return version.replace(/^opencode\s+v?/i, "");
}

/**
 * Decide which OpenCode generation the store-bound doctor checks describe (the
 * session store, the plugin cache). Plain doctor and the issue report share it.
 *
 * 1. A CLI that reports a version decides, using `selectOpenCodeStoreHost`, so an
 *    OpenCode 2 CLI wins over an OpenCode 1 CLI that PATH resolves first.
 * 2. With no usable version (OpenCode Desktop ships no CLI to ask, or the CLI
 *    would not run), the OpenCode store on disk decides. OpenCode Desktop 2.x
 *    would otherwise count as OpenCode 1, because an unknown version maps to 1.
 * 3. Otherwise OpenCode 1 is a guess, and the description says so.
 *
 * `readStoreGeneration` is only called in case 2.
 */
export async function chooseOpenCodeHostGeneration(
    reports: readonly OpenCodeInstallationReport[],
    readStoreGeneration: () => OpenCodeStoreGeneration | Promise<OpenCodeStoreGeneration>,
): Promise<OpenCodeHostChoice> {
    const selection = selectOpenCodeStoreHost(reports, openCodeHostGenerationFromVersion);
    const host = selection?.host;
    if (host && /\d/.test(host.version)) {
        return {
            generation: openCodeHostGenerationFromVersion(host.version),
            source: "cli",
            host,
            version: openCodeVersionLabel(host.version),
            shadowedVersion:
                selection?.shadowed && reports[0]
                    ? openCodeVersionLabel(reports[0].version)
                    : null,
            noVersion: null,
        };
    }

    const noVersion = !host ? "none" : host.kind === "desktop" ? "desktop" : "cli";
    const store = await readStoreGeneration();
    return {
        generation: store === "unknown" ? "v1" : store,
        source: store === "unknown" ? "guess" : "store",
        host: null,
        version: null,
        shadowedVersion: null,
        noVersion,
    };
}

/**
 * The host choice as one plain sentence, e.g. "OpenCode 2.4.2 CLI" or
 * "OpenCode 2 (from the OpenCode store, because OpenCode Desktop does not
 * report its version)". It never contains a path, so the issue report can show it.
 */
export function describeOpenCodeHostChoice(choice: OpenCodeHostSummary): string {
    const major = choice.generation === "v2" ? 2 : 1;
    if (choice.source === "cli") {
        const behind = choice.shadowedVersion
            ? ` (an OpenCode ${choice.shadowedVersion} CLI comes first on PATH)`
            : "";
        return `OpenCode ${choice.version ?? major} CLI${behind}`;
    }
    const why =
        choice.noVersion === "desktop"
            ? "OpenCode Desktop does not report its version"
            : choice.noVersion === "cli"
              ? "the OpenCode CLI did not report a version"
              : "no OpenCode install was found";
    if (choice.source === "store") {
        return `OpenCode ${major} (from the OpenCode store, because ${why})`;
    }
    return `OpenCode ${major} (a guess: ${why}, and no readable OpenCode store shows which version wrote it)`;
}

export function getAvailableModels(binary?: string | null): string[] {
    const output = runOpenCode(["models"], binary);
    if (output === null) return [];
    return output
        .split("\n")
        .map((l) => l.trim())
        .filter(Boolean);
}
