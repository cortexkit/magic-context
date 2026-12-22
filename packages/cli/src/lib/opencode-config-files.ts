/**
 * OpenCode's global settings can live in `opencode.json`, `opencode.jsonc`, or
 * both. OpenCode 1 merges them with `opencode.jsonc` winning, and OpenCode 2
 * loads them as separate documents, so a plugin entry or a compaction setting
 * in either file is live. Everything that asks what the global settings say, or
 * changes them, has to look at both files; this module is the one place that
 * reads them.
 */
import { existsSync, realpathSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import { appendJsoncArrayValues, setJsoncValue } from "@magic-context/core/shared/jsonc-edit";
import {
    createScanner,
    findNodeAtLocation,
    type JSONPath,
    parseTree,
} from "jsonc-parser/lib/esm/main.js";
import { writeFileAtomic } from "./atomic-write";
import {
    ConfigParseError,
    parseJsoncPreservingComments,
    readJsoncTextForEdit,
} from "./jsonc-config";
import type { OpenCodePluginConfigKey } from "./opencode-plugin-registration";
import { getOpenCodeConfigDir } from "./paths";

/** In the order OpenCode reads them: a setting in a later file wins. */
const OPENCODE_CONFIG_NAMES = ["opencode.json", "opencode.jsonc"] as const;

/** One existing, parsed settings file. */
export interface OpenCodeConfigFile {
    path: string;
    /** File name, for messages. */
    name: string;
    /** Relative plugin paths in the file resolve against this directory. */
    configDir: string;
    /** Parsed with comment-json, so stringifying it keeps the file's comments. */
    config: Record<string, unknown>;
    bom: string;
    text: string;
}

export interface OpenCodeConfigFiles {
    /** Existing files that parsed, in the order OpenCode reads them. */
    files: OpenCodeConfigFile[];
    /** Existing files that could not be read or parsed. While there are any, nothing may be written. */
    unreadable: Array<{ path: string; name: string; error: Error }>;
}

export function openCodeConfigFilePaths(configDir = getOpenCodeConfigDir()): string[] {
    return OPENCODE_CONFIG_NAMES.map((name) => join(configDir, name));
}

/**
 * The settings files to consider together with `path`: both standard names when
 * it is one of them, otherwise only `path` itself.
 */
export function siblingOpenCodeConfigPaths(path: string): string[] {
    return (OPENCODE_CONFIG_NAMES as readonly string[]).includes(basename(path))
        ? openCodeConfigFilePaths(dirname(path))
        : [path];
}

/**
 * The existing files among `paths`. When one name is a symbolic link to the
 * other, only the later name stays: seen as two files, the single plugin entry
 * would look like a duplicate, and removing "the other one" would remove both.
 */
function existingConfigPaths(paths: readonly string[]): string[] {
    const existing = paths
        .filter((path) => existsSync(path))
        .map((path) => ({ path, target: realpathSync(path) }));
    return existing
        .filter(
            ({ target }, index) =>
                !existing.slice(index + 1).some((later) => later.target === target),
        )
        .map(({ path }) => path);
}

export function readOpenCodeConfigFiles(
    paths: readonly string[] = openCodeConfigFilePaths(),
): OpenCodeConfigFiles {
    const result: OpenCodeConfigFiles = { files: [], unreadable: [] };
    for (const path of existingConfigPaths(paths)) {
        const name = basename(path);
        try {
            const { bom, text } = readJsoncTextForEdit(path);
            let config: Record<string, unknown>;
            try {
                config = parseJsoncPreservingComments(text);
            } catch (error) {
                throw new ConfigParseError(path, text, error);
            }
            result.files.push({ path, name, configDir: dirname(path), config, bom, text });
        } catch (error) {
            result.unreadable.push({
                path,
                name,
                error: error instanceof Error ? error : new Error(String(error)),
            });
        }
    }
    return result;
}

/** Read the files for a write; throws, naming the file, when any of them cannot be parsed. */
export function readOpenCodeConfigFilesForUpdate(
    paths: readonly string[] = openCodeConfigFilePaths(),
): OpenCodeConfigFile[] {
    const { files, unreadable } = readOpenCodeConfigFiles(paths);
    const [first] = unreadable;
    if (first) throw first.error;
    return files;
}

/**
 * The parsed configs with the file OpenCode reads last first. Readers that want
 * a single answer (such as the registered version) take the first match, which
 * is the entry setup and `doctor --fix` keep when both files hold one.
 */
export function configsByPrecedence(
    files: readonly OpenCodeConfigFile[],
): Array<Record<string, unknown>> {
    return files.map((file) => file.config).reverse();
}

/** `file` with its text edited; the file on disk is untouched until it is written. */
export function editOpenCodeConfigFile(
    file: OpenCodeConfigFile,
    edit: (text: string) => string,
): OpenCodeConfigFile {
    let text: string;
    try {
        text = edit(file.text);
        if (text === file.text) return file;
        return { ...file, text, config: parseJsoncPreservingComments(text) };
    } catch (error) {
        throw new Error(
            `Could not edit ${file.path}: ${error instanceof Error ? error.message : String(error)}`,
            { cause: error },
        );
    }
}

/** `files` with the one at `path` edited. */
export function editOpenCodeConfigFileAt(
    files: readonly OpenCodeConfigFile[],
    path: string,
    edit: (text: string) => string,
): OpenCodeConfigFile[] {
    return files.map((file) => (file.path === path ? editOpenCodeConfigFile(file, edit) : file));
}

/**
 * Write the files whose text changed and return their paths. The file OpenCode
 * reads last goes first: when an entry moves into it from the other file, an
 * interrupted write leaves a duplicate instead of no entry at all.
 */
export function writeChangedOpenCodeConfigFiles(
    before: readonly OpenCodeConfigFile[],
    after: readonly OpenCodeConfigFile[],
): string[] {
    const written: string[] = [];
    for (const file of [...after].reverse()) {
        if (before.find(({ path }) => path === file.path)?.text === file.text) continue;
        writeFileAtomic(file.path, file.bom + file.text);
        written.push(file.path);
    }
    return written;
}

/**
 * The file a setting that is in neither file is written to: `opencode.jsonc`
 * when it exists, else `opencode.json`. Undefined when neither exists.
 */
export function defaultOpenCodeConfigFile(
    files: readonly OpenCodeConfigFile[],
): OpenCodeConfigFile | undefined {
    return files.at(-1);
}

/** Append `entry` to a file's plugin array, creating the array when it is missing. */
export function appendPluginEntry(
    file: OpenCodeConfigFile,
    key: OpenCodePluginConfigKey,
    entry: unknown,
): OpenCodeConfigFile {
    return editOpenCodeConfigFile(file, (text) =>
        Array.isArray(file.config[key])
            ? appendJsoncArrayValues(text, [key], [entry])
            : setJsoncValue(text, [key], [entry]),
    );
}

const TOKEN_COMMA = 5;
const TOKEN_EOF = 17;

function findCommaOffset(text: string, start: number, end: number): number | undefined {
    const scanner = createScanner(text, true);
    scanner.setPosition(start);
    for (;;) {
        const kind = scanner.scan();
        const offset = scanner.getTokenOffset();
        if (kind === TOKEN_EOF || offset >= end) return undefined;
        if (kind === TOKEN_COMMA) return offset;
    }
}

/**
 * Remove one array entry and its separator, and nothing else. Every comment
 * stays, including one on the line of the entry before it, which the shared
 * `removeJsoncArrayEntries` drops when it removes the last entry.
 */
export function removeJsoncArrayEntryAt(text: string, path: JSONPath, index: number): string {
    const root = parseTree(text, [], { allowTrailingComma: true });
    const array = root && findNodeAtLocation(root, path);
    const entries = array?.type === "array" ? (array.children ?? []) : [];
    const entry = entries[index];
    if (!array || !entry) return text;
    const next = entries[index + 1];
    const previous = entries[index - 1];
    let start = entry.offset;
    let end = entry.offset + entry.length;

    const following = findCommaOffset(text, end, next?.offset ?? array.offset + array.length - 1);
    const preceding =
        following === undefined && previous
            ? findCommaOffset(text, previous.offset + previous.length, start)
            : undefined;
    let edited = text;
    if (following !== undefined) {
        edited = edited.slice(0, following) + edited.slice(following + 1);
        if (following === end) while (/[ \t]/.test(edited[end] ?? "")) end++;
    }
    if (!next) {
        let gap = start;
        while (/[ \t]/.test(edited[gap - 1] ?? "")) gap--;
        if (edited[gap - 1] !== "\n") start = gap;
    }
    edited = edited.slice(0, start) + edited.slice(end);

    // Drop the line when the entry was all it held.
    const lineStart = edited.lastIndexOf("\n", start - 1) + 1;
    const newline = edited.indexOf("\n", start);
    if (lineStart > 0 && newline !== -1 && edited.slice(lineStart, newline).trim() === "") {
        edited = edited.slice(0, lineStart) + edited.slice(newline + 1);
    }
    return preceding === undefined
        ? edited
        : edited.slice(0, preceding) + edited.slice(preceding + 1);
}

function isRecord(value: unknown): value is Record<string, unknown> {
    return value !== null && typeof value === "object" && !Array.isArray(value);
}

export type CompactionKey = "auto" | "prune" | "background";

/**
 * Turn the given `compaction` settings off. For each one the value OpenCode ends
 * up with is the one in the last file that sets it; when that is not `false` it
 * is changed there, so the value in the other file cannot win. A setting no file
 * has goes to the file that holds the `compaction` block, else the default file.
 */
export function disableCompactionSettings(
    files: readonly OpenCodeConfigFile[],
    keys: readonly CompactionKey[],
): OpenCodeConfigFile[] {
    const setIn = new Map<CompactionKey, { path: string; value: unknown }>();
    let blockPath: string | undefined;
    for (const { path, config } of files) {
        const block = config.compaction;
        if (block === undefined) continue;
        blockPath = path;
        if (!isRecord(block)) {
            // A malformed block replaces everything an earlier file set.
            setIn.clear();
            continue;
        }
        for (const key of keys) {
            if (block[key] !== undefined) setIn.set(key, { path, value: block[key] });
        }
    }

    const targets = new Map<string, CompactionKey[]>();
    for (const key of keys) {
        const current = setIn.get(key);
        if (current?.value === false) continue;
        const path = current?.path ?? blockPath ?? defaultOpenCodeConfigFile(files)?.path;
        if (path !== undefined) targets.set(path, [...(targets.get(path) ?? []), key]);
    }
    return files.map((file) => {
        const off = targets.get(file.path);
        if (!off) return file;
        return editOpenCodeConfigFile(file, (text) =>
            isRecord(file.config.compaction)
                ? off.reduce((next, key) => setJsoncValue(next, ["compaction", key], false), text)
                : setJsoncValue(
                      text,
                      ["compaction"],
                      Object.fromEntries(off.map((key) => [key, false])),
                  ),
        );
    });
}
