/**
 * Session worklines: independent lines of work that share ONE project identity.
 *
 * A project can host several unrelated efforts (two tools, a migration
 * and a rewrite). Every session on that projectPath used to see every project
 * memory, so the lines bled into each other's context. A workline is a named
 * lane a session binds itself to; it carries its own five category names and
 * owns a set of memories. A bound session sees its own lane's memories plus the
 * shared (unowned) ones, never another lane's.
 *
 * Ownership is DERIVED, not stored on the row — no schema migration, and an
 * upstream merge stays conflict-free:
 *   1. an explicit claim in the store wins (`claims[memoryId] = workline`),
 *   2. otherwise the lane the memory's `source_session_id` was bound to when it
 *      WROTE the memory (`authorLanes`), so leaving a lane later does not make
 *      the memories written there shared; a merge of one lane's memories claims
 *      the canonical row into that lane
 *   3. otherwise the memory is shared and every session sees it.
 *
 * The store is one JSON file next to the context DB, keyed by the host's
 * project identity (Pi: the `dir:<hash>` / `git:<commit>` string that is also
 * the memories' `project_path`; OpenCode: its project path). The identity is
 * what the memory rows are filed under, so a session started from a
 * subdirectory of the project resolves to the same entry as one started from
 * its root, and the lanes always match the memories they own.
 * Writes go through a temp file + rename so a crash never leaves a
 * half-written store. A store that cannot be READ is never written over: reads
 * then see no lanes (fail-open) and mutations refuse (fail-closed), so a damaged
 * file cannot erase every project's lanes.
 *
 * Pi-side only: the pi-plugin registers `ctx_workline` and filters injection and
 * search by it. OpenCode sessions and dreamer runs are always unbound and see
 * the whole project. A pi-subagents child (its own short-lived session id) is
 * unbound itself but resolves its top-level ancestor's binding for injection,
 * so it sees exactly the board of the agent that spawned it.
 */

import { existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { getMagicContextStorageDir } from "../../shared/data-path";
import { log } from "../../shared/logger";

export const WORKLINE_CATEGORY_COUNT = 5;

export interface Workline {
    name: string;
    /** The lane's own five category names, in the order the session declared them. */
    categories: string[];
    createdAt: number;
}

export interface ProjectWorklineEntry {
    worklines: Record<string, Workline>;
    /** sessionId -> workline name. */
    bindings: Record<string, string>;
    /** memoryId -> workline name. */
    claims: Record<string, string>;
    /**
     * sessionId -> the lane that session was bound to when it last wrote a
     * memory. Ownership is read from here, not from `bindings`: a session that
     * later leaves or changes lanes must not turn the memories it already wrote
     * shared, which would expose a whole lane's work to every other lane.
     */
    authorLanes: Record<string, string>;
}

export interface WorklineStore {
    version: 1;
    projects: Record<string, ProjectWorklineEntry>;
}

export interface BoundWorkline {
    name: string;
    workline: Workline;
    projectKey: string;
}

const EMPTY_ENTRY: ProjectWorklineEntry = {
    worklines: {},
    bindings: {},
    claims: {},
    authorLanes: {},
};

/** Tests redirect the single process-wide store file so parallel test files cannot share it. */
let storePathOverride: string | null = null;

export function setWorklineStorePathForTests(path: string | null): void {
    storePathOverride = path;
}

function emptyStore(): WorklineStore {
    return { version: 1, projects: {} };
}

/**
 * Why the store on disk could not be used. A read failure means every lane
 * and binding is temporarily unknown; writing over it would destroy them for
 * good, so mutations refuse until the file is readable again.
 */
export class WorklineStoreUnavailableError extends Error {
    constructor(
        readonly file: string,
        readonly cause: unknown,
    ) {
        super(
            `The workline store at ${file} is unreadable (${describeCause(cause)}); nothing was changed. Repair or remove the file to use worklines again.`,
        );
        this.name = "WorklineStoreUnavailableError";
    }
}

function describeCause(cause: unknown): string {
    if (cause instanceof SyntaxError) return "invalid JSON";
    return cause instanceof Error ? cause.message : String(cause);
}

function storePath(): string {
    return storePathOverride ?? join(getMagicContextStorageDir(), "worklines.json");
}

function readStoreRaw(): string {
    const file = storePath();
    if (!existsSync(file)) return "";
    return readFileSync(file, "utf8");
}

function parseStore(raw: string): WorklineStore {
    if (raw === "") return emptyStore();
    const file = storePath();
    try {
        const parsed = JSON.parse(raw) as Partial<WorklineStore>;
        if (
            parsed.version !== 1 ||
            typeof parsed.projects !== "object" ||
            parsed.projects === null ||
            Array.isArray(parsed.projects)
        ) {
            throw new SyntaxError("not a version 1 workline store");
        }
        const stale = Object.keys(parsed.projects).filter(
            (key) => !PROJECT_IDENTITY_KEY_PATTERN.test(key),
        );
        if (stale.length > 0 && !legacyKeyWarningIssued) {
            legacyKeyWarningIssued = true;
            log(
                `[magic-context] workline store: ${stale.length} entr${stale.length === 1 ? "y is" : "ies are"} keyed by a working directory from an earlier build (${stale.join(", ")}). Pi reads lanes by project identity (dir:/git:) and will not find them; re-apply the workline in those projects. Nothing was deleted.`,
            );
        }
        return { version: 1, projects: parsed.projects };
    } catch (cause) {
        // Never write over a store that could not be read: the next write would
        // replace every project's lanes with a near-empty file. Reads stay
        // fail-open (no lanes known), writes fail closed.
        throw new WorklineStoreUnavailableError(file, cause);
    }
}

function readStore(): WorklineStore {
    return parseStore(readStoreRaw());
}

/**
 * Read the store for a session's visibility. A damaged store hides every lane
 * (the session sees the whole project) instead of failing the context pass;
 * mutations go through `readStore` and refuse instead.
 */
let warnedUnreadableStore = false;

function readStoreForVisibility(): WorklineStore {
    try {
        return readStore();
    } catch (error) {
        // Fail open, but never silently: the session now sees every lane.
        if (!warnedUnreadableStore) {
            warnedUnreadableStore = true;
            log(
                `[magic-context] ${error instanceof Error ? error.message : String(error)} Showing every memory this session.`,
            );
        }
        return emptyStore();
    }
}

/**
 * Write only if the file still holds `expectedRaw`. Returns false when another
 * writer got there first, so the caller can redo its change on the new store.
 */
function writeStoreIfUnchanged(store: WorklineStore, expectedRaw: string): boolean {
    if (readStoreRaw() !== expectedRaw) return false;
    writeStore(store);
    return true;
}

function writeStore(store: WorklineStore): void {
    const file = storePath();
    mkdirSync(dirname(file), { recursive: true });
    const tmp = `${file}.${process.pid}.tmp`;
    writeFileSync(tmp, JSON.stringify(store, null, 2), "utf8");
    renameSync(tmp, file);
}

const PROJECT_IDENTITY_KEY_PATTERN = /^(dir|git):/;
let legacyKeyWarningIssued = false;

/** Project identity -> store key. The identity is already canonical on every host. */
export function worklineProjectKey(projectPath: string): string {
    return projectPath;
}
function entryAt(store: WorklineStore, key: string): ProjectWorklineEntry {
    const entry = store.projects[key];
    if (!entry) return EMPTY_ENTRY;
    return {
        worklines: entry.worklines ?? {},
        bindings: entry.bindings ?? {},
        claims: entry.claims ?? {},
        authorLanes: entry.authorLanes ?? {},
    };
}

/** The store entry of a project identity, or null when it has none yet. */
function resolveProjectEntry(
    store: WorklineStore,
    projectPath: string,
): { key: string; entry: ProjectWorklineEntry } | null {
    const key = worklineProjectKey(projectPath);
    const entry = store.projects[key];
    return entry ? { key, entry: entryAt(store, key) } : null;
}

/**
 * The entry a write lands in: the project's own entry, or a fresh one under
 * its identity.
 */
function entryToWrite(
    store: WorklineStore,
    projectPath: string,
): { key: string; entry: ProjectWorklineEntry } {
    const found = resolveProjectEntry(store, projectPath);
    if (found) return { key: found.key, entry: found.entry };
    const key = worklineProjectKey(projectPath);
    return { key, entry: { worklines: {}, bindings: {}, claims: {}, authorLanes: {} } };
}

/**
 * Read, change, write — but never over another writer's change. Two Pi
 * processes may bind sessions at the same moment; the whole file is replaced
 * on write, so a stale read would drop the other process's lane. The raw
 * bytes read first are compared with the file right before the rename; a
 * mismatch means someone wrote in between, and the change is re-applied on
 * top of the fresh store. Refused changes write nothing.
 */
function mutate<T>(
    projectPath: string,
    change: (entry: ProjectWorklineEntry) => T,
): { result: T; key: string } {
    // The host always resolves a real identity; a blank one means it could not,
    // and a blank store key would be an orphan entry no reader can match.
    if (projectPath.trim().length === 0) {
        return {
            result: "Error: could not resolve the project identity; nothing was changed." as T,
            key: "",
        };
    }
    for (let attempt = 0; attempt < MUTATE_ATTEMPTS; attempt += 1) {
        let raw: string;
        let store: WorklineStore;
        try {
            raw = readStoreRaw();
            store = parseStore(raw);
        } catch (error) {
            // The mutation functions return the user-facing message, so an
            // unreadable store surfaces as that message, not as a tool error.
            return {
                result: `Error: ${error instanceof Error ? error.message : String(error)}` as T,
                key: "",
            };
        }
        const { key, entry } = entryToWrite(store, projectPath);
        const before = JSON.stringify(entry);
        const result = change(entry);
        // A refused change (its message starts with "Error:") must leave no
        // trace: writing anyway would persist an empty project entry for a
        // path that was never allowed to register one.
        if (typeof result === "string" && result.startsWith("Error:")) {
            return { result, key };
        }
        // A change that altered nothing (a binding probe, leaving when unbound,
        // releasing ids nobody claimed) must not rewrite the file either: a
        // pointless rename inside another process's read-write window makes
        // that process's compare-and-swap fail for no reason.
        if (JSON.stringify(entry) === before) return { result, key };
        store.projects[key] = entry;
        // Test seam: lets a test act as a second process inside the race window.
        if (hooks.betweenReadAndWrite) hooks.betweenReadAndWrite();
        if (writeStoreIfUnchanged(store, raw)) return { result, key };
        // Lost the race: re-read and re-apply on top of the other writer's store.
    }
    return {
        result: "Error: the workline store kept changing while this call ran; nothing was changed. Try again." as T,
        key: "",
    };
}

const MUTATE_ATTEMPTS = 5;

/** Test-only hooks into the race window; production code never sets them. */
export const worklineStoreHooks = {
    betweenReadAndWrite: undefined as (() => void) | undefined,
};
const hooks = worklineStoreHooks;

export function validateWorklineName(name: unknown): string | null {
    if (typeof name !== "string") return "Error: 'name' must be a string.";
    const trimmed = name.trim();
    if (trimmed.length === 0) return "Error: 'name' must not be empty.";
    if (trimmed.length > 64) return "Error: 'name' must be at most 64 characters.";
    return null;
}

export function validateWorklineCategories(categories: unknown): string[] | string {
    if (!Array.isArray(categories) || categories.length !== WORKLINE_CATEGORY_COUNT) {
        return `Error: 'categories' must list exactly ${WORKLINE_CATEGORY_COUNT} names.`;
    }
    const names: string[] = [];
    for (const category of categories) {
        if (typeof category !== "string") return "Error: every category name must be a string.";
        const trimmed = category.trim();
        if (trimmed.length === 0) return "Error: category names must not be empty.";
        if (trimmed.length > 48) return "Error: category names must be at most 48 characters.";
        if (!/^[A-Z][A-Z0-9_]*$/.test(trimmed))
            return `Error: category name '${trimmed}' must be UPPER_SNAKE_CASE (letters, digits, underscores), like the default categories.`;
        if (names.includes(trimmed)) return `Error: category name '${trimmed}' is repeated.`;
        names.push(trimmed);
    }
    return names;
}

/** Create a lane and bind the calling session to it. */
export function applyWorkline(args: {
    projectPath: string;
    sessionId: string;
    name: string;
    categories: string[];
}): string {
    const { projectPath, sessionId, name, categories } = args;
    return mutate(projectPath, (entry) => {
        if (entry.worklines[name]) {
            return `Error: a workline named '${name}' already exists in this project. Use action="join" to bind this session to it.`;
        }
        // The store validates too: a caller that skips the tool wrapper must not
        // be able to widen what a lane's sessions may write.
        const categoryNames = validateWorklineCategories(categories);
        if (typeof categoryNames === "string") return categoryNames;
        entry.worklines[name] = { name, categories: categoryNames, createdAt: Date.now() };
        entry.bindings[sessionId] = name;
        return `Created and bound workline '${name}'. Its categories: ${categoryNames.join(" / ")}.`;
    }).result;
}

export function joinWorkline(args: {
    projectPath: string;
    sessionId: string;
    name: string;
}): string {
    const { projectPath, sessionId, name } = args;
    return mutate(projectPath, (entry) => {
        if (!entry.worklines[name]) {
            return `Error: no workline named '${name}' in this project. Use action="list" to see the lanes.`;
        }
        entry.bindings[sessionId] = name;
        return `Bound this session to workline '${name}'.`;
    }).result;
}

/**
 * A forked or cloned session takes over its parent's place in the project: same
 * lane binding, same authorship record. Without this the fork would be unbound
 * (project-wide view of every lane) and the memories it writes would be shared.
 * Returns what was inherited, or null when the parent had nothing to pass on.
 */
export function inheritWorkline(args: {
    projectPath: string;
    parentSessionId: string;
    sessionId: string;
}): { workline: string; authored: boolean } | null {
    const { projectPath, parentSessionId, sessionId } = args;
    if (parentSessionId === sessionId) return null;
    return mutate(projectPath, (entry) => {
        const lane = entry.bindings[parentSessionId];
        const authored = entry.authorLanes[parentSessionId];
        if (!lane && !authored) return null;
        if (lane) entry.bindings[sessionId] = lane;
        if (authored) entry.authorLanes[sessionId] = authored;
        return { workline: lane ?? authored, authored: Boolean(authored) };
    }).result;
}

export function leaveWorkline(args: { projectPath: string; sessionId: string }): string {
    const { projectPath, sessionId } = args;
    return mutate(projectPath, (entry) => {
        const previous = entry.bindings[sessionId];
        if (previous === undefined) return "This session is not bound to a workline.";
        delete entry.bindings[sessionId];
        // Memories this session wrote while on the lane stay with the lane
        // (authorLanes is kept); say so, or the model assumes they became shared.
        const kept = Object.values(entry.authorLanes).filter((lane) => lane === previous).length;
        const authored = entry.authorLanes[sessionId] === previous;
        return authored
            ? `Left workline '${previous}'. This session sees every memory in the project again. The memories it wrote while on that workline stay with '${previous}' and are now hidden from this session; use ctx_workline claim/release to move them, or join '${previous}' again to see them.`
            : `Left workline '${previous}'. This session sees every memory in the project again.`;
    }).result;
}

export function claimMemories(args: {
    projectPath: string;
    sessionId: string;
    ids: number[];
    workline?: string;
}): string {
    const { projectPath, sessionId, ids } = args;
    return mutate(projectPath, (entry) => {
        const target = args.workline ?? entry.bindings[sessionId];
        if (!target)
            return "Error: this session is not bound to a workline. Apply or join one first.";
        if (!entry.worklines[target]) return `Error: workline '${target}' no longer exists.`;
        // An empty id list only checks the binding (the tool uses it to refuse
        // an unbound session before looking ids up); it changes nothing.
        if (ids.length === 0) return "This session is bound; nothing to claim.";
        // An explicit claim is one lane's decision about a row. A second lane
        // taking it over silently would drop the row out of the first lane's
        // board with no notice, so the holder has to release it first.
        const stolen = ids.filter((id) => {
            const holder = entry.claims[String(id)];
            return holder !== undefined && holder !== target;
        });
        if (stolen.length > 0) {
            const holders = [...new Set(stolen.map((id) => entry.claims[String(id)]))].join(", ");
            return `Error: ${stolen.join(", ")} already claimed by '${holders}'. A session on that workline has to release it before another lane can claim it.`;
        }
        for (const id of ids) entry.claims[String(id)] = target;
        return `Assigned ${ids.length} ${ids.length === 1 ? "memory" : "memories"} to workline '${target}': ${ids.join(", ")}.`;
    }).result;
}

export function releaseMemories(args: {
    projectPath: string;
    sessionId: string;
    ids: number[];
}): string {
    const { projectPath, sessionId, ids } = args;
    return mutate(projectPath, (entry) => {
        const caller = entry.bindings[sessionId];
        // Only the lane that holds a claim may give it up. Without this a
        // session on lane A could release lane B's claim on a shared-authored
        // memory, turning it shared and pulling it into A's own view.
        for (const id of ids) {
            const owner = entry.claims[String(id)];
            if (owner !== undefined && owner !== caller) {
                return caller
                    ? `Error: memory ${id} belongs to workline '${owner}', not '${caller}'; nothing was released.`
                    : `Error: memory ${id} belongs to workline '${owner}'; this session is not bound to it, so it cannot release it.`;
            }
        }
        let released = 0;
        for (const id of ids) {
            if (entry.claims[String(id)] !== undefined) {
                delete entry.claims[String(id)];
                released += 1;
            }
        }
        return `Released ${released} of ${ids.length} ${ids.length === 1 ? "memory" : "memories"} back to shared.`;
    }).result;
}

export function listWorklines(projectPath: string, sessionId: string): string {
    const store = readStoreForVisibility();
    const found = resolveProjectEntry(store, projectPath);
    if (!found)
        return 'This project has no worklines yet. Use action="apply" to create the first. (Lanes from an earlier build were keyed by working directory; if you expected one here, re-apply it — the old entries stay in the store file but are no longer matched.)';
    const names = Object.keys(found.entry.worklines).sort();
    const bound = found.entry.bindings[sessionId];
    const lines = [`Worklines in this project (${names.length}), project ${found.key}:`];
    for (const name of names) {
        const workline = found.entry.worklines[name];
        const claimed = Object.values(found.entry.claims).filter((owner) => owner === name).length;
        const marker = name === bound ? "  <- this session" : "";
        lines.push(`- ${name}: ${workline.categories.join(" / ")} (${claimed} claimed)${marker}`);
    }
    if (bound === undefined)
        lines.push("This session is not bound to a workline and sees every memory.");
    return lines.join("\n");
}

/** The lane a session is bound to right now, or null when it sees the whole project. */
export function resolveBoundWorkline(
    projectPath: string | undefined,
    sessionId: string | null | undefined,
): BoundWorkline | null {
    // No session or no project identity to resolve against: there is nothing to bind
    // to, so the caller sees the whole project (fail-open).
    if (!sessionId || !projectPath) return null;
    const store = readStoreForVisibility();
    const found = resolveProjectEntry(store, projectPath);
    if (!found) return null;
    const name = found.entry.bindings[sessionId];
    if (name === undefined) return null;
    const workline = found.entry.worklines[name];
    if (!workline) return null;
    return { name, workline, projectKey: found.key };
}

/** Explicit claim first, then the lane the author's session is bound to. */
function ownerOfMemory(
    entry: ProjectWorklineEntry,
    memory: { id: number; sourceSessionId: string | null },
): string | undefined {
    // An explicit claim wins; otherwise the lane the author was writing in
    // when it wrote this memory (recorded at write time), falling back to the
    // author's current binding for memories written before that record existed.
    const author = memory.sourceSessionId;
    if (!author) return entry.claims[String(memory.id)];
    return entry.claims[String(memory.id)] ?? entry.authorLanes[author] ?? entry.bindings[author];
}

/**
 * Record that `sessionId` wrote a memory while on its current lane. Called by
 * the write path after the memory row exists; a no-op for an unbound session
 * (its memories are shared) and for a lane that no longer exists.
 */
export function recordMemoryAuthorship(args: { projectPath: string; sessionId: string }): string {
    const { projectPath, sessionId } = args;
    return mutate(projectPath, (entry) => {
        const lane = entry.bindings[sessionId];
        if (!lane || !entry.worklines[lane]) return "This session is not bound to a workline.";
        if (entry.authorLanes[sessionId] === lane) return "Already recorded.";
        entry.authorLanes[sessionId] = lane;
        return `Recorded authorship in workline '${lane}'.`;
    }).result;
}

/**
 * The predicate every read path shares. A bound session hides a memory when its
 * owner is a DIFFERENT lane; an unbound session hides nothing.
 */
export function createWorklineVisibility(
    bound: BoundWorkline | null,
): (memory: { id: number; sourceSessionId: string | null }) => boolean {
    if (!bound) return () => true;
    const store = readStoreForVisibility();
    const entry = entryAt(store, bound.projectKey);
    return (memory) => {
        const owner = ownerOfMemory(entry, memory);
        return owner === undefined || owner === bound.name;
    };
}

/**
 * Who may REWRITE a memory by id. Reading is wider than editing: an unbound
 * session reads every lane's memories (project-wide view) but may only edit
 * the shared ones — otherwise `leave -> edit -> rejoin` would rewrite any
 * lane's memory. A bound session edits its own lane's and the shared ones.
 */
export function createWorklineEditPermission(
    projectPath: string,
    bound: BoundWorkline | null,
): (memory: { id: number; sourceSessionId: string | null }) => boolean {
    const store = readStoreForVisibility();
    const entry = entryAt(store, bound?.projectKey ?? projectPath);
    return (memory) => {
        const owner = ownerOfMemory(entry, memory);
        return bound ? owner === undefined || owner === bound.name : owner === undefined;
    };
}

/**
 * The lane a memory belongs to under the ownership rules, or null when it is
 * shared, or null when the project has no lanes.
 */
export function worklineOwningMemory(
    projectPath: string,
    memory: { id: number; sourceSessionId: string | null },
): string | null {
    const found = resolveProjectEntry(readStoreForVisibility(), projectPath);
    if (!found) return null;
    return ownerOfMemory(found.entry, memory) ?? null;
}

/**
 * The prompt addendum a bound session receives. It tells the model which lane it
 * is in, which category names that lane uses, and how many foreign memories
 * were withheld so an empty-looking board is not mistaken for a lost store.
 */
export function renderWorklineAddendum(
    bound: BoundWorkline,
    hiddenCount: number,
    /** True when the reader is a subagent: it shares the lane but cannot act on it. */
    readOnly = false,
): string {
    return [
        "<memory-workline>",
        `This session works in the workline '${bound.name}', one of several independent lines of work sharing this project. ${hiddenCount} ${hiddenCount === 1 ? "memory belongs" : "memories belong"} to other worklines and ${hiddenCount === 1 ? "is" : "are"} not shown here (counted when this block was rendered; ctx_workline list shows the lanes as they are now).`,
        `Categories of this workline (prefer these when writing memories; the default five also work): ${bound.workline.categories.join(", ")}. Memories in a workline category are not tidied by the dreamer's curation pass.`,
        readOnly
            ? "This session is a subagent: it reads the workline of the agent that spawned it and cannot change it. Report what you found back to that agent; it owns the memory board."
            : "Memories this session writes belong to this workline: other worklines do not see them. That stays true after this session leaves or joins another workline — the lane a memory belongs to is recorded when it is written, not taken from the session's current binding. Use ctx_workline to list, claim, join or leave worklines.",
        "</memory-workline>",
    ].join("\n");
}

/** The sessions bound to any lane of the project. */
export function boundSessionIds(projectPath: string): string[] {
    const found = resolveProjectEntry(readStoreForVisibility(), projectPath);
    if (!found) return [];
    return Object.entries(found.entry.bindings)
        .filter(([, lane]) => found.entry.worklines[lane] !== undefined)
        .map(([sessionId]) => sessionId);
}
