import { readFileSync, statSync } from "node:fs";
import { dirname, isAbsolute, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { log } from "../shared/logger";
import { listOpenCodeConfigFiles, type OpenCodeSide } from "../shared/opencode-config-files";
import { ownEntry, type PluginList, parsePluginList } from "./plugin-list";
import { PACKAGE_NAME, packageVersionAbove } from "./plugin-package";

/** The entry of our package that OpenCode 1 uses on one side. */
export interface ConfiguredPlugin {
    /** The entry's text, for example `@cortexkit/opencode-magic-context@0.49.1`. */
    entry: string;
    /** False for an entry without a version and for `@latest`. */
    isPinned: boolean;
    /** The version, tag or range behind the `@`; null when not pinned or empty. */
    pinnedVersion: string | null;
    configPath: string;
}

export interface SideSettings {
    configured: ConfiguredPlugin | null;
    /** A plugin entry that leads to a source checkout of our package. */
    checkout: { version: string; configPath: string } | null;
}

export interface ReadSettingsOptions {
    /** The top folder of the project's repository, when the host has named it. */
    worktree?: string;
    /** Skip the log lines. For reading again what was just read and logged. */
    quiet?: boolean;
}

function describeEntry(entry: string, configPath: string): ConfiguredPlugin {
    const version = entry.slice(PACKAGE_NAME.length + 1);
    const isPinned = entry !== PACKAGE_NAME && version !== "latest";
    return { entry, isPinned, pinnedVersion: isPinned && version ? version : null, configPath };
}

/** The version of our package when a path entry leads to a checkout of it, else null. */
function checkoutVersion(spec: string, configPath: string): string | null {
    const isPath = spec.startsWith("file://") || spec.startsWith(".") || isAbsolute(spec);
    if (!isPath) return null;
    try {
        const path = spec.startsWith("file://")
            ? fileURLToPath(spec)
            : resolve(dirname(configPath), spec);
        return packageVersionAbove(statSync(path).isDirectory() ? path : dirname(path));
    } catch {
        // Not a usable path, or nothing is there.
        return null;
    }
}

function readPluginList(configPath: string, quiet: boolean): PluginList | null {
    let text: string;
    try {
        text = readFileSync(configPath, "utf8");
    } catch {
        return null;
    }
    try {
        return parsePluginList(text);
    } catch (error) {
        if (!quiet) {
            log(`[auto-update-checker] WARN: ignoring broken config file ${configPath}`, error);
        }
        return null;
    }
}

/**
 * Read all config files of one side of OpenCode 1. The last file with an entry
 * for our package decides, and in that file the last entry.
 */
export function readSideSettings(
    directory: string,
    side: OpenCodeSide,
    options: ReadSettingsOptions = {},
): SideSettings {
    const quiet = options.quiet === true;
    const settings: SideSettings = { configured: null, checkout: null };
    const files = listOpenCodeConfigFiles({
        directory,
        hostGeneration: "v1",
        side,
        searchAbove: { worktree: options.worktree },
    });
    for (const configPath of files) {
        const list = readPluginList(configPath, quiet);
        if (!list) continue;
        for (const { spec } of list.entries) {
            const version = checkoutVersion(spec, configPath);
            if (version) settings.checkout = { version, configPath };
        }
        const own = ownEntry(list);
        if (!own) continue;
        const weaker = settings.configured?.configPath;
        if (!quiet && weaker && weaker !== configPath) {
            log(
                `[auto-update-checker] plugin entry in ${configPath} replaces the one in ${weaker}`,
            );
        }
        settings.configured = describeEntry(own.spec, configPath);
    }
    return settings;
}

/** The entry of our package that OpenCode 1 uses for this project on one side, or null. */
export function findConfiguredPlugin(
    directory: string,
    side: OpenCodeSide,
): ConfiguredPlugin | null {
    return readSideSettings(directory, side).configured;
}
