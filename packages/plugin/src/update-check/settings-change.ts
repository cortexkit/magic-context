import {
    accessSync,
    chownSync,
    closeSync,
    constants,
    fchmodSync,
    fsyncSync,
    openSync,
    readdirSync,
    readFileSync,
    realpathSync,
    renameSync,
    rmSync,
    statSync,
    writeFileSync,
} from "node:fs";
import { basename, dirname, join } from "node:path";
import type { WrittenEntry } from "../shared/auto-update-provenance";
import { log } from "../shared/logger";
import type { OpenCodeSide } from "../shared/opencode-config-files";
import { ownEntry, parsePluginList, replaceEntry } from "./plugin-list";
import { PACKAGE_NAME } from "./plugin-package";

const LEFTOVER_AGE_MS = 60 * 60 * 1000;

/** One entry of ours that is to name another version. */
export interface EntryChange {
    side: OpenCodeSide;
    configPath: string;
    /** The entry's text now. */
    from: string;
}

/** The notes about settings files, by real path. Undefined removes a file's note. */
export type NoteChanges = Record<string, WrittenEntry | undefined>;

export interface SettingsChangeOptions {
    /** Reads the settings again: do all sides to be changed use this entry now? */
    isInEffect: (entry: string) => boolean;
    /** The notes as they are now. */
    notes: Record<string, WrittenEntry>;
    /** Keep these notes for later checks. Throws when that is not possible. */
    saveNotes: (changes: NoteChanges) => void;
}

export type SettingsChangeResult = { ok: true } | { ok: false; reason: string };

/** The name under which a settings file is remembered: its real path. */
export function settingsFileKey(configPath: string): string {
    try {
        return realpathSync(configPath);
    } catch {
        return configPath;
    }
}

function readSettingsText(configPath: string): string {
    const bytes = readFileSync(configPath);
    const text = bytes.toString("utf8");
    // Bytes that are not UTF-8 would not survive being written back.
    if (!Buffer.from(text, "utf8").equals(bytes)) {
        throw new Error(`${configPath} is not a UTF-8 file`);
    }
    return text;
}

/** Remove temporary files that a write left behind when its process was killed. */
function removeLeftovers(target: string): void {
    const start = `${basename(target)}.mc-tmp-`;
    for (const name of readdirSync(dirname(target))) {
        if (!name.startsWith(start) || !/^\d+$/.test(name.slice(start.length))) continue;
        const path = join(dirname(target), name);
        try {
            // A younger one can belong to a write of another process.
            if (Date.now() - statSync(path).mtimeMs > LEFTOVER_AGE_MS) rmSync(path);
        } catch {
            // Another process removed it first, or it must wait for the next write.
        }
    }
}

/**
 * Replace a settings file in one step. The new text goes to a file next to it
 * first, so a stop in the middle leaves the old file whole. A symbolic link
 * stays a link: the file it leads to is the one replaced.
 *
 * `former` is the text that the change was made from. Throws when the file has
 * another one by now, because somebody else's edit would be lost.
 */
function writeSettingsText(configPath: string, former: string, text: string): void {
    const target = realpathSync(configPath);
    const { mode, uid, gid } = statSync(target);
    const temporary = `${target}.mc-tmp-${process.pid}`;
    removeLeftovers(target);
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
        if (readSettingsText(target) !== former) {
            throw new Error(`${configPath} was changed by somebody else at the same time`);
        }
        renameSync(temporary, target);
    } catch (error) {
        rmSync(temporary, { force: true });
        throw error;
    }
}

interface PlannedWrite {
    change: EntryChange;
    former: string;
    text: string;
}

/** The new text of every file, one write for each. Throws when one cannot be changed safely. */
function planWrites(changes: EntryChange[], to: string): Map<string, PlannedWrite> {
    const writes = new Map<string, PlannedWrite>();
    for (const change of changes) {
        accessSync(change.configPath, constants.R_OK | constants.W_OK);
        const former = readSettingsText(change.configPath);
        const entry = ownEntry(parsePluginList(former, change.side));
        if (entry?.spec !== change.from) {
            throw new Error(`the plugin entry in ${change.configPath} has changed`);
        }
        const text = replaceEntry(former, entry, to);
        writes.set(settingsFileKey(change.configPath), { change, former, text });
    }
    return writes;
}

/**
 * Take back an update that did not succeed. The file is read as it is now and
 * only our entry is replaced, so that everything somebody else changed in the
 * meantime stays.
 */
function takeBack({ side, configPath, from }: EntryChange, to: string): void {
    try {
        const text = readSettingsText(configPath);
        const entry = parsePluginList(text, side)
            .filter((item) => item.spec === to)
            .at(-1);
        if (entry) writeSettingsText(configPath, text, replaceEntry(text, entry, from));
    } catch (error) {
        log(
            `[auto-update-checker] WARN: could not put the former plugin entry back in ${configPath}`,
            error,
        );
    }
}

/** Why the entries cannot be changed, or null. Changes nothing. */
export function findObstacle(changes: EntryChange[], version: string): string | null {
    try {
        planWrites(changes, `${PACKAGE_NAME}@${version}`);
        return null;
    } catch (error) {
        return String(error);
    }
}

/**
 * Make all given entries name `version`, or leave all of them as they are.
 *
 * The notes are saved before the first write, together with the former entries.
 * So the entries are known as the updater's own whenever the process stops.
 */
export function changeConfiguredVersion(
    changes: EntryChange[],
    version: string,
    options: SettingsChangeOptions,
): SettingsChangeResult {
    const { isInEffect, notes, saveNotes } = options;
    const to = `${PACKAGE_NAME}@${version}`;
    let writes: Map<string, PlannedWrite>;
    try {
        // All new texts are worked out before the first write: a file that cannot
        // be changed must stop the change of the other one too.
        writes = planWrites(changes, to);
        saveNotes(
            Object.fromEntries(
                [...writes].map(([file, { change }]) => [
                    file,
                    { written: to, former: change.from },
                ]),
            ),
        );
    } catch (error) {
        return { ok: false, reason: String(error) };
    }

    let reason = "a settings file does not show the new version";
    let ok = false;
    const written: EntryChange[] = [];
    try {
        for (const { change, former, text } of writes.values()) {
            writeSettingsText(change.configPath, former, text);
            written.push(change);
        }
        ok = isInEffect(to);
    } catch (error) {
        reason = String(error);
    }

    // A file that we did not write can have the new entry too, from another
    // OpenCode's check at the same time. That one stays.
    if (!ok) for (const change of written) takeBack(change, to);
    try {
        const settled: NoteChanges = {};
        for (const [file, { change }] of writes) {
            const entry = ownEntry(parsePluginList(readSettingsText(file), change.side));
            settled[file] = entry?.spec === to ? { written: to } : notes[file];
        }
        saveNotes(settled);
    } catch (error) {
        // The notes from before the writes stay. They name both entries, so nothing is lost.
        log("[auto-update-checker] WARN: could not complete the note about the settings", error);
    }
    return ok ? { ok } : { ok, reason };
}
