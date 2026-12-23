import { readFileSync, statSync } from "node:fs";
import { dirname, isAbsolute, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { log } from "../shared/logger";
import { listOpenCodeConfigFiles, type OpenCodeSide } from "../shared/opencode-config-files";
import {
    isAliasOfOwnPackage,
    ownEntry,
    type PluginListEntry,
    parsePluginList,
} from "./plugin-list";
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
    /** Why nothing may be changed on this side, or null. */
    hold: string | null;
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

/** The entries of one config file, or null when it exists but cannot be read or understood. */
function readPluginEntries(
    configPath: string,
    side: OpenCodeSide,
    quiet: boolean,
): PluginListEntry[] | null {
    try {
        return parsePluginList(readFileSync(configPath, "utf8"), side);
    } catch (error) {
        const { code = "" } = error as NodeJS.ErrnoException;
        // No file, or a folder with its name.
        if (["ENOENT", "ENOTDIR", "EISDIR"].includes(code)) return [];
        if (!quiet) {
            log(`[auto-update-checker] WARN: cannot understand config file ${configPath}`, error);
        }
        return null;
    }
}

/** Whether the settings in `OPENCODE_CONFIG_CONTENT`, which OpenCode prefers to every file here, name us. */
function contentNamesUs(): boolean {
    const content = process.env.OPENCODE_CONFIG_CONTENT;
    if (!content) return false;
    try {
        return parsePluginList(content, "server").some(({ spec }) => spec.includes(PACKAGE_NAME));
    } catch {
        // OpenCode replaces {env:NAME} before it parses the text, so it may understand more than we do.
        return true;
    }
}

function hasSeveralNames(configPath: string): boolean {
    return (statSync(configPath, { throwIfNoEntry: false })?.nlink ?? 1) > 1;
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
    let configured: ConfiguredPlugin | null = null;
    let checkout: SideSettings["checkout"] = null;
    let alias: string | null = null;
    /** A file we cannot understand, with more say than the one in `configured`. */
    let unclear: string | null = null;
    const files = listOpenCodeConfigFiles({
        directory,
        hostGeneration: "v1",
        side,
        searchAbove: { worktree: options.worktree },
    });
    for (const configPath of files) {
        const entries = readPluginEntries(configPath, side, quiet);
        if (!entries) {
            unclear = configPath;
            continue;
        }
        for (const { spec } of entries) {
            const version = checkoutVersion(spec, configPath);
            if (version) checkout = { version, configPath };
            if (isAliasOfOwnPackage(spec)) alias = configPath;
        }
        const own = ownEntry(entries);
        if (!own) continue;
        const weaker = configured?.configPath;
        if (!quiet && weaker && weaker !== configPath) {
            log(
                `[auto-update-checker] plugin entry in ${configPath} replaces the one in ${weaker}`,
            );
        }
        configured = describeEntry(own.spec, configPath);
        unclear = null;
    }
    let hold: string | null = null;
    if (side === "server" && contentNamesUs()) hold = "OPENCODE_CONFIG_CONTENT names the plugin";
    else if (alias) hold = `${alias} names the plugin through npm:`;
    else if (unclear) hold = `${unclear} may name the plugin, but could not be understood`;
    else if (configured && hasSeveralNames(configured.configPath)) {
        // Writing replaces the file, which would part it from its other names.
        hold = `${configured.configPath} has more than one hard link`;
    }
    return { configured, checkout, hold };
}

/** The entry of our package that OpenCode 1 uses for this project on one side, or null. */
export function findConfiguredPlugin(
    directory: string,
    side: OpenCodeSide,
): ConfiguredPlugin | null {
    return readSideSettings(directory, side).configured;
}
