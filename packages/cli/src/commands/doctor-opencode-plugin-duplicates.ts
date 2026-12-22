/**
 * Doctor check for Magic Context being registered more than once in the
 * OpenCode config.
 *
 * OpenCode 2 loads the legacy `plugin` array and its native `plugins` array
 * together. Two entries for the same npm package with different specifiers
 * (for example `@latest` under `plugin` and `@0.42.6` or a bare package name
 * under `plugins`) are two separate installs to the host: it loads the first,
 * and the second fails with "Duplicate plugin ID: opencode-magic-context" and
 * shows up as a second, failed row in OpenCode's plugin list. OpenCode's own
 * `opencode plugin add` appends a bare entry under `plugins` without looking
 * at `plugin`, so this state is reachable without our CLI ever writing twice.
 * The two entries can also sit in different files, because OpenCode reads both
 * `opencode.json` and `opencode.jsonc`.
 *
 * The check reports every Magic Context entry across both files and keys. Under
 * `doctor --fix` it keeps exactly one npm entry, and it refuses to guess in
 * the two cases where removing an entry could lose something the user chose:
 * a local development checkout next to an npm entry, and two npm entries
 * carrying different options.
 */
import { isDeepStrictEqual } from "node:util";
import { setJsoncValue } from "@magic-context/core/shared/jsonc-edit";
import { isDevPathPluginEntry, matchesPluginEntry, pluginEntryPackage } from "../adapters/opencode";
import {
    editOpenCodeConfigFileAt,
    type OpenCodeConfigFile,
    removeJsoncArrayEntryAt,
} from "../lib/opencode-config-files";
import {
    OPENCODE_PLUGIN_ENTRY_WITH_VERSION,
    OPENCODE_PLUGIN_NAME,
} from "../lib/opencode-plugin-cache";
import {
    type OpenCodePluginConfigKey,
    readPluginEntries,
} from "../lib/opencode-plugin-registration";

export interface MagicContextPluginEntry {
    /** Path and name of the settings file holding the entry. */
    path: string;
    fileName: string;
    key: OpenCodePluginConfigKey;
    index: number;
    entry: unknown;
    /** Package reference as written, e.g. `@cortexkit/opencode-magic-context@latest`. */
    specifier: string;
    kind: "npm" | "dev-path";
    /** Options carried by a tuple (`[pkg, options]`) or object (`{ package, options }`) entry. */
    options: unknown;
}

export type PluginDuplicatePlan =
    | { action: "none"; entries: MagicContextPluginEntry[] }
    | {
          action: "leave";
          reason: "dev-path" | "conflicting-options";
          entries: MagicContextPluginEntry[];
      }
    | {
          action: "dedupe";
          entries: MagicContextPluginEntry[];
          keep: MagicContextPluginEntry;
          remove: MagicContextPluginEntry[];
          /**
           * The entry written in place of `keep`, when the kept entry had no
           * options and a removed entry did: the options move onto the kept
           * specifier so deduping never drops user configuration.
           */
          replacement?: unknown;
      };

function entryOptions(entry: unknown): unknown {
    if (Array.isArray(entry)) return entry[1];
    if (entry !== null && typeof entry === "object") {
        return (entry as { options?: unknown }).options;
    }
    return undefined;
}

function hasOptions(options: unknown): boolean {
    if (options === undefined || options === null) return false;
    if (typeof options === "object" && !Array.isArray(options)) {
        return Object.keys(options as Record<string, unknown>).length > 0;
    }
    return true;
}

/** Bare package name or `@latest`: the entries that follow new releases. */
function followsLatest(specifier: string): boolean {
    return specifier === OPENCODE_PLUGIN_NAME || specifier === OPENCODE_PLUGIN_ENTRY_WITH_VERSION;
}

/**
 * Every Magic Context entry (npm or verified local checkout) in the settings
 * files, across both plugin keys, in the order the files are read.
 */
export function listMagicContextPluginEntries(
    files: readonly OpenCodeConfigFile[],
): MagicContextPluginEntry[] {
    const out: MagicContextPluginEntry[] = [];
    for (const file of files) {
        for (const { key, index, entry } of readPluginEntries(file.config)) {
            const specifier = pluginEntryPackage(entry);
            if (specifier === null) continue;
            let kind: MagicContextPluginEntry["kind"] | null = null;
            if (matchesPluginEntry(entry, OPENCODE_PLUGIN_NAME)) kind = "npm";
            else if (isDevPathPluginEntry(entry, file.configDir)) kind = "dev-path";
            if (kind === null) continue;
            out.push({
                path: file.path,
                fileName: file.name,
                key,
                index,
                entry,
                specifier,
                kind,
                options: entryOptions(entry),
            });
        }
    }
    return out;
}

/** True when more than one settings file holds one of `entries`. */
export function spansConfigFiles(entries: readonly MagicContextPluginEntry[]): boolean {
    return new Set(entries.map((entry) => entry.path)).size > 1;
}

/** Decide what `doctor --fix` would do with the Magic Context entries in the settings files. */
export function planPluginDuplicates(files: readonly OpenCodeConfigFile[]): PluginDuplicatePlan {
    const entries = listMagicContextPluginEntries(files);
    if (entries.length <= 1) return { action: "none", entries };

    if (entries.some((entry) => entry.kind === "dev-path")) {
        return { action: "leave", reason: "dev-path", entries };
    }

    const optionSets: unknown[] = [];
    for (const entry of entries) {
        if (!hasOptions(entry.options)) continue;
        if (!optionSets.some((seen) => isDeepStrictEqual(seen, entry.options))) {
            optionSets.push(entry.options);
        }
    }
    if (optionSets.length > 1) {
        return { action: "leave", reason: "conflicting-options", entries };
    }

    // An entry in the file OpenCode reads last wins over any in the other file.
    // Within one file, keep an entry that follows new releases when one exists.
    // Among equals, prefer the one already carrying the options, then the one the
    // host loads first (it is the copy currently active; later copies fail as
    // duplicates).
    const lastPath = entries.at(-1)?.path;
    const rank = (entry: MagicContextPluginEntry): number =>
        (entry.path === lastPath ? 4 : 0) +
        (followsLatest(entry.specifier) ? 2 : 0) +
        (hasOptions(entry.options) ? 1 : 0);
    let keep = entries[0] as MagicContextPluginEntry;
    for (const entry of entries) {
        if (rank(entry) > rank(keep)) keep = entry;
    }
    const remove = entries.filter((entry) => entry !== keep);

    let replacement: unknown;
    const carried = optionSets[0];
    if (!hasOptions(keep.options) && carried !== undefined) {
        const donor = entries.find((entry) => isDeepStrictEqual(entry.options, carried));
        if (Array.isArray(donor?.entry)) {
            const tuple = [...(donor.entry as unknown[])];
            tuple[0] = keep.specifier;
            replacement = tuple;
        } else {
            replacement = { ...(donor?.entry as Record<string, unknown>), package: keep.specifier };
        }
    }

    return { action: "dedupe", entries, keep, remove, replacement };
}

/**
 * The settings files with a dedupe plan applied. Only the affected entries'
 * text changes, so comments and formatting stay as they are.
 */
export function applyPluginDuplicatePlan(
    files: readonly OpenCodeConfigFile[],
    plan: Extract<PluginDuplicatePlan, { action: "dedupe" }>,
): OpenCodeConfigFile[] {
    let next = [...files];
    if (plan.replacement !== undefined) {
        next = editOpenCodeConfigFileAt(next, plan.keep.path, (text) =>
            setJsoncValue(text, [plan.keep.key, plan.keep.index], plan.replacement),
        );
    }
    return removePluginEntries(next, plan.remove);
}

/** The settings files without the given entries. */
export function removePluginEntries(
    files: readonly OpenCodeConfigFile[],
    entries: readonly MagicContextPluginEntry[],
): OpenCodeConfigFile[] {
    let next = [...files];
    // Remove from the highest index down so earlier indices stay valid.
    for (const entry of [...entries].sort((a, b) => b.index - a.index)) {
        next = editOpenCodeConfigFileAt(next, entry.path, (text) =>
            removeJsoncArrayEntryAt(text, [entry.key], entry.index),
        );
    }
    return next;
}

export function describePluginEntry(entry: MagicContextPluginEntry): string {
    const suffix = hasOptions(entry.options) ? " (with options)" : "";
    const kind = entry.kind === "dev-path" ? "dev path " : "";
    return `${entry.key}[${entry.index}]: ${kind}${entry.specifier}${suffix}`;
}

export const PLUGIN_DUPLICATES_LEFT = {
    "dev-path":
        "A local development checkout is registered next to another Magic Context entry; leaving every entry in place — remove the one you do not want by hand",
    "conflicting-options":
        "Two Magic Context entries carry different options; leaving every entry in place — merge the options into one entry by hand",
} as const;

export interface PluginDuplicateCheckReporter {
    warn(message: string): void;
    pass(message: string): void;
    info(message: string): void;
}

/**
 * Doctor step: report duplicate Magic Context registrations and, when `fix`
 * is set, return the settings files with the redundant npm entries removed. The
 * caller writes the files that changed.
 */
export function checkPluginDuplicates(
    files: readonly OpenCodeConfigFile[],
    options: { fix?: boolean },
    report: PluginDuplicateCheckReporter,
): readonly OpenCodeConfigFile[] {
    const plan = planPluginDuplicates(files);
    if (plan.action === "none") return files;

    const spans = spansConfigFiles(plan.entries);
    const names = [...new Set(plan.entries.map((entry) => entry.fileName))].join(" and ");
    const where = (entry: MagicContextPluginEntry) => (spans ? `${entry.fileName} ` : "");
    report.warn(
        `Magic Context is registered ${plan.entries.length} times in ${names}; OpenCode loads the first and fails the rest as duplicates`,
    );
    for (const entry of plan.entries) {
        report.info(`  ${where(entry)}${describePluginEntry(entry)}`);
    }

    if (plan.action === "leave") {
        report.warn(PLUGIN_DUPLICATES_LEFT[plan.reason]);
        return files;
    }

    if (!options.fix) {
        report.info(
            `  Run 'doctor --fix' to keep ${where(plan.keep)}${plan.keep.key}[${plan.keep.index}] (${plan.keep.specifier}) and remove the others`,
        );
        return files;
    }

    const next = applyPluginDuplicatePlan(files, plan);
    const removedFrom = [...new Set(plan.remove.map((entry) => entry.fileName))].join(" and ");
    report.pass(
        `Removed ${plan.remove.length} duplicate Magic Context ${plan.remove.length === 1 ? "entry" : "entries"} from ${removedFrom}; kept ${plan.keep.specifier} under "${plan.keep.key}"${spans ? ` in ${plan.keep.fileName}` : ""}${plan.replacement !== undefined ? " with the removed entry's options" : ""}`,
    );
    return next;
}
