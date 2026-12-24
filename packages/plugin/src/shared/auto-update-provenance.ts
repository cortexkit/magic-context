import { existsSync, readFileSync } from "node:fs";
import { isRecord } from "./record-type-guard";

export const AUTO_UPDATE_CHECK_STATE_FILENAME = "last-update-check.json";

/** The entry of ours that the updater wrote last into one OpenCode settings file. */
export interface WrittenEntry {
    written: string;
    /**
     * The entry that stood there before. Only present between the note and the
     * change of the file: after a stop in that moment, the file has one of the two.
     */
    former?: string;
}

/** An install that was started and whose end is not known yet. */
export interface UnfinishedInstall {
    version: string;
    /** The temporary folder that the install command uses. */
    folder: string;
    startedMs: number;
}

export interface AutoUpdateCheckState {
    lastCheckedMs?: number;
    /** By the settings file's real path. */
    settingsFiles?: Record<string, WrittenEntry>;
    installing?: UnfinishedInstall;
    /** The version whose failed update the person has already been told about. */
    reportedVersion?: string;
    /**
     * Earlier versions remembered one entry for all files. It still counts for a
     * file that has no entry in `settingsFiles`, and is no longer written.
     */
    updaterPinnedSpec?: string;
    updaterPinnedAt?: number;
}

const isText = (value: unknown): value is string => typeof value === "string" && value.length > 0;
const isNumber = (value: unknown): value is number => Number.isFinite(value);

function readWrittenEntries(value: unknown): Record<string, WrittenEntry> | undefined {
    if (!isRecord(value)) return undefined;
    const entries: Record<string, WrittenEntry> = {};
    for (const [file, note] of Object.entries(value)) {
        if (!isRecord(note) || !isText(note.written)) continue;
        entries[file] = { written: note.written };
        if (isText(note.former)) entries[file].former = note.former;
    }
    return entries;
}

function readUnfinishedInstall(value: unknown): UnfinishedInstall | undefined {
    if (!isRecord(value)) return undefined;
    const { version, folder, startedMs } = value;
    if (!isText(version) || !isText(folder) || !isNumber(startedMs)) return undefined;
    return { version, folder, startedMs };
}

export function readAutoUpdateCheckState(path: string): AutoUpdateCheckState | null {
    if (!existsSync(path)) return null;
    try {
        const raw = JSON.parse(readFileSync(path, "utf-8")) as unknown;
        if (!isRecord(raw)) return null;
        const state: AutoUpdateCheckState = {};
        if (isNumber(raw.lastCheckedMs)) state.lastCheckedMs = raw.lastCheckedMs;
        const settingsFiles = readWrittenEntries(raw.settingsFiles);
        if (settingsFiles) state.settingsFiles = settingsFiles;
        const installing = readUnfinishedInstall(raw.installing);
        if (installing) state.installing = installing;
        if (isText(raw.reportedVersion)) state.reportedVersion = raw.reportedVersion;
        if (isText(raw.updaterPinnedSpec)) state.updaterPinnedSpec = raw.updaterPinnedSpec;
        if (isNumber(raw.updaterPinnedAt)) state.updaterPinnedAt = raw.updaterPinnedAt;
        return state;
    } catch {
        return null;
    }
}

/**
 * Whether the updater wrote this entry. `settingsFile` is the real path of the
 * file it stands in. A caller that does not know the file gets the answer for
 * any file.
 */
export function isUpdaterPinnedSpec(
    state: AutoUpdateCheckState | null,
    configuredSpec: string,
    settingsFile?: string,
): boolean {
    if (!state) return false;
    const isOurs = (note: WrittenEntry) =>
        note.written === configuredSpec || note.former === configuredSpec;
    const notes = state.settingsFiles ?? {};
    if (settingsFile === undefined) {
        if (Object.values(notes).some(isOurs)) return true;
    } else {
        const note = notes[settingsFile];
        if (note) return isOurs(note);
    }
    return state.updaterPinnedSpec === configuredSpec && state.updaterPinnedAt !== undefined;
}
