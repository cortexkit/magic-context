import {
    accessSync,
    chownSync,
    closeSync,
    constants,
    existsSync,
    fchmodSync,
    fsyncSync,
    openSync,
    readFileSync,
    realpathSync,
    renameSync,
    rmSync,
    statSync,
    writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { log } from "../shared/logger";
import { getOpenCodeGlobalConfigDir } from "../shared/opencode-config-dir";
import type { OpenCodeSide } from "../shared/opencode-config-files";
import { runHostCommand } from "./host-command";
import { ownEntry, type PluginList, parsePluginList, replaceEntry } from "./plugin-list";
import { PACKAGE_NAME } from "./plugin-package";

/** One entry of ours that is to name another version. */
export interface EntryChange {
    side: OpenCodeSide;
    configPath: string;
    /** The entry's text now. */
    from: string;
}

export interface SettingsChangeOptions {
    signal: AbortSignal;
    /** Reads the settings again: do all sides to be changed use this entry now? */
    isInEffect: (entry: string) => boolean;
    commandTimeoutMs?: number;
}

export type SettingsChangeResult = { ok: true } | { ok: false; reason: string };

function readSettingsText(configPath: string): string {
    const bytes = readFileSync(configPath);
    const text = bytes.toString("utf8");
    // Bytes that are not UTF-8 would not survive being written back.
    if (!Buffer.from(text, "utf8").equals(bytes)) {
        throw new Error(`${configPath} is not a UTF-8 file`);
    }
    return text;
}

/**
 * Replace a settings file in one step. The new text goes to a file next to it
 * first, so a stop in the middle leaves the old file whole. A symbolic link
 * stays a link: the file it leads to is the one replaced.
 */
function writeSettingsText(configPath: string, text: string): void {
    const target = realpathSync(configPath);
    const { mode, uid, gid } = statSync(target);
    const temporary = `${target}.mc-tmp-${process.pid}`;
    // A leftover, or a link somebody put there, must not be written through.
    rmSync(temporary, { force: true });
    try {
        const file = openSync(temporary, "wx", 0o600);
        try {
            writeFileSync(file, text);
            fchmodSync(file, mode & 0o7777);
            fsyncSync(file);
        } finally {
            closeSync(file);
        }
        const created = statSync(temporary);
        if (created.uid !== uid || created.gid !== gid) {
            try {
                chownSync(temporary, uid, gid);
            } catch {
                // Only an administrator may give a file away. Then the new file
                // belongs to the user who runs OpenCode.
            }
        }
        renameSync(temporary, target);
    } catch (error) {
        rmSync(temporary, { force: true });
        throw error;
    }
}

/** The file's text with our deciding entry replaced. Throws when that is not safe. */
function changedText(change: EntryChange, to: string): string {
    accessSync(change.configPath, constants.R_OK | constants.W_OK);
    const text = readSettingsText(change.configPath);
    const entry = ownEntry(parsePluginList(text));
    if (entry?.spec !== change.from) {
        throw new Error(`the plugin entry in ${change.configPath} has changed`);
    }
    return replaceEntry(text, entry, to);
}

/**
 * Take back an update that did not succeed. The files are read as they are now
 * and only our entry is replaced, so that everything somebody else changed in
 * the meantime stays.
 */
function takeBack(changes: EntryChange[], to: string): void {
    for (const { configPath, from } of changes) {
        try {
            const text = readSettingsText(configPath);
            const entry = parsePluginList(text)
                .entries.filter((item) => item.spec === to)
                .at(-1);
            if (entry) writeSettingsText(configPath, replaceEntry(text, entry, from));
        } catch (error) {
            log(
                `[auto-update-checker] WARN: could not put the former plugin entry back in ${configPath}`,
                error,
            );
        }
    }
}

/**
 * Whether OpenCode's own command would change exactly the files that decide.
 *
 * It always writes both sides, in the global folder: into the `.json` file if
 * there is one, else into the `.jsonc` file. In that file it keeps the first
 * entry of a package and removes the others.
 */
function hostCommandFits(changes: EntryChange[]): boolean {
    const globalDir = getOpenCodeGlobalConfigDir();
    return (["server", "tui"] as const).every((side) => {
        const change = changes.find((candidate) => candidate.side === side);
        if (!change) return false;
        const name = side === "tui" ? "tui" : "opencode";
        const json = join(globalDir, `${name}.json`);
        const written = existsSync(json) ? json : join(globalDir, `${name}.jsonc`);
        if (change.configPath !== written) return false;
        const list: PluginList = parsePluginList(readSettingsText(written));
        return list.ownMentions === 1;
    });
}

function changeFilesDirectly(
    changes: EntryChange[],
    to: string,
    options: SettingsChangeOptions,
): SettingsChangeResult {
    // Work out all new texts before the first write: a file that cannot be
    // changed must stop the change of the other one too.
    const writes = changes.map((change) => ({ change, text: changedText(change, to) }));
    let reason = "a settings file does not show the new version";
    try {
        for (const { change, text } of writes) writeSettingsText(change.configPath, text);
        if (options.isInEffect(to)) return { ok: true };
    } catch (error) {
        reason = String(error);
    }
    takeBack(changes, to);
    return { ok: false, reason };
}

/** Make all given entries name `version`, or leave all of them as they are. */
export async function changeConfiguredVersion(
    changes: EntryChange[],
    version: string,
    options: SettingsChangeOptions,
): Promise<SettingsChangeResult> {
    const to = `${PACKAGE_NAME}@${version}`;
    try {
        for (const change of changes) changedText(change, to);
        if (options.signal.aborted) return { ok: false, reason: "cancelled" };

        if (hostCommandFits(changes)) {
            const end = await runHostCommand(version, {
                signal: options.signal,
                timeoutMs: options.commandTimeoutMs,
            });
            if (end.kind !== "not-started") {
                if (end.kind === "succeeded" && options.isInEffect(to)) return { ok: true };
                takeBack(changes, to);
                const reason = end.kind === "failed" ? end.reason : "it did not change both files";
                return { ok: false, reason: `opencode plugin: ${reason}` };
            }
            log(
                `[auto-update-checker] opencode could not be started (${end.reason}); changing the settings files directly`,
            );
            if (options.signal.aborted) return { ok: false, reason: "cancelled" };
        }
        return changeFilesDirectly(changes, to, options);
    } catch (error) {
        return { ok: false, reason: String(error) };
    }
}
