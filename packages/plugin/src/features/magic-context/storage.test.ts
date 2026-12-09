import { afterEach, describe, expect, it } from "bun:test";
import { existsSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
    clearUnpublishedAutoSearchNoHints,
    getUnpublishedAutoSearchNoHint,
    rememberUnpublishedAutoSearchNoHint,
} from "../../shared/auto-search-lifecycle";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { stableStringify } from "../../shared/stable-json";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { patchSessionMeta, seedSessionMeta } from "./__tests__/session-meta-fixture";
import { acquireCompartmentLease, isCompartmentLeaseHeld } from "./compartment-lease";
import {
    getCompartments,
    promoteRecompStaging,
    replaceAllCompartmentStateAndBumpDepth,
    saveRecompStagingPass,
} from "./compartment-storage";
import { runMigrations } from "./migrations";
import {
    type AutoSearchHintDecision,
    addNote,
    appendAutoSearchHintDecision,
    appendNoteNudgeAnchor,
    buildCompartmentBlock,
    clearPendingOps,
    clearSession,
    closeDatabase,
    dismissNote,
    flushAutoSearchHintDecisionRetirement,
    getAutoSearchHintDecisions,
    getNoteNudgeAnchors,
    getOrCreateSessionMeta,
    getPendingOps,
    getPendingSmartNotes,
    getSessionNotes,
    getSmartNotes,
    getTagById,
    getTagsBySession,
    getTopNBySize,
    insertTag,
    markNoteReady,
    openDatabase,
    pruneAutoSearchHintDecisions,
    pruneNoteNudgeAnchors,
    queuePendingOp,
    removeAutoSearchHintDecisionByMessageId,
    removeNoteNudgeAnchorByMessageId,
    removePendingOp,
    replaceAllSessionNotes,
    updateNote,
    updateSessionMeta,
    updateTagStatus,
} from "./storage";
import { ensureColumn, initializeDatabase } from "./storage-db";
import { sessionMetaCollectionSelect } from "./storage-session-collections";

const tempDirs: string[] = [];
const originalXdgDataHome = process.env.XDG_DATA_HOME;

afterEach(() => {
    closeDatabase();
    if (originalXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = originalXdgDataHome;

    for (const dir of tempDirs) {
        try {
            rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
        } catch {
            // Ignore EBUSY on Windows
        }
    }
    tempDirs.length = 0;
});

function makeTempDir(prefix: string): string {
    const dir = createTestTempDirFromPath(join(tmpdir(), prefix));
    tempDirs.push(dir);
    return dir;
}

function useTempDataHome(prefix: string): string {
    const dataHome = makeTempDir(prefix);
    process.env.XDG_DATA_HOME = dataHome;
    return dataHome;
}

function resolveDbPath(dataHome: string): string {
    // Plugin v0.16+ — shared cortexkit/magic-context path. See data-path.ts.
    return join(dataHome, "cortexkit", "magic-context", "context.db");
}

function makeMemoryDatabase(): Database {
    const db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    return db;
}

function seedAutoSearchHintDecisions(
    db: Database,
    sessionId: string,
    entries: readonly AutoSearchHintDecision[],
): void {
    // The list is not a column of the session row in every store layout; the
    // fixture helper writes it wherever this layout keeps it.
    seedSessionMeta(db, {
        session_id: sessionId,
        auto_search_hint_decisions: stableStringify(entries),
    });
}

describe("magic-context storage", () => {
    it("ensureColumn tolerates a sibling adding the column between PRAGMA and ALTER", () => {
        //#given
        const dir = makeTempDir("mc-ensure-column-race-");
        const dbPath = join(dir, "race.db");
        const dbA = new Database(dbPath);
        const dbB = new Database(dbPath);
        dbA.exec("CREATE TABLE race_table (id INTEGER PRIMARY KEY)");
        let siblingApplied = false;
        const racingDb = {
            prepare: dbA.prepare.bind(dbA),
            exec: (sql: string) => {
                if (!siblingApplied && sql.includes("ADD COLUMN raced_column")) {
                    siblingApplied = true;
                    dbB.exec("ALTER TABLE race_table ADD COLUMN raced_column TEXT");
                }
                return dbA.exec(sql);
            },
        } as unknown as Database;

        //#when / then
        expect(() => ensureColumn(racingDb, "race_table", "raced_column", "TEXT")).not.toThrow();
        const columns = dbA.prepare("PRAGMA table_info(race_table)").all() as Array<{
            name?: string;
        }>;
        expect(columns.some((row) => row.name === "raced_column")).toBe(true);

        closeQuietly(dbA);
        closeQuietly(dbB);
    });

    it("opens file DB with WAL mode, busy timeout, and required tables", () => {
        //#given
        const dataHome = useTempDataHome("context-storage-open-");
        //#when
        const db = openDatabase();
        const wal = db.prepare("PRAGMA journal_mode").get() as { journal_mode: string };
        const timeout = db.prepare("PRAGMA busy_timeout").get() as Record<string, number>;
        const tables = db
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .all() as Array<{ name: string }>;
        //#then
        expect(wal.journal_mode.toLowerCase()).toBe("wal");
        expect(Object.values(timeout)[0]).toBe(5000);
        expect(existsSync(resolveDbPath(dataHome))).toBe(true);
        expect(tables.map((t) => t.name)).toEqual(
            expect.arrayContaining([
                "tags",
                "pending_ops",
                "source_contents",
                "session_meta",
                "notes",
            ]),
        );
        closeDatabase();
    });

    it("handles tags and pending-ops CRUD with session scoping", () => {
        //#given
        const db = makeMemoryDatabase();
        const sessionId = "ses-1";
        const tagA = insertTag(db, sessionId, "m-1", "message", 120, 1);
        const tagB = insertTag(db, sessionId, "m-2", "tool", 420, 2);
        queuePendingOp(db, sessionId, tagA, "drop");
        queuePendingOp(db, sessionId, tagB, "drop");
        //#when
        updateTagStatus(db, sessionId, tagA, "dropped");
        const tags = getTagsBySession(db, sessionId);
        const oneTag = getTagById(db, sessionId, tagA);
        const top = getTopNBySize(db, sessionId, 1);
        const pending = getPendingOps(db, sessionId);
        removePendingOp(db, sessionId, tagA);
        clearPendingOps(db, sessionId);
        //#then
        expect(tags).toHaveLength(2);
        expect(oneTag?.status).toBe("dropped");
        expect(top[0]?.tagNumber).toBe(tagB);
        expect(pending.map((op) => op.operation)).toEqual(["drop", "drop"]);
        expect(getPendingOps(db, sessionId)).toEqual([]);
        closeQuietly(db);
    });

    it("updates session meta and clears session-scoped state", () => {
        //#given
        const db = makeMemoryDatabase();
        const sessionId = "ses-meta";
        insertTag(db, sessionId, "m-3", "message", 90, 1);
        //#when
        const initialMeta = getOrCreateSessionMeta(db, sessionId);
        updateSessionMeta(db, sessionId, {
            counter: 7,
            lastNudgeTokens: 20_000,
            lastNudgeBand: "near",
            isSubagent: true,
        });
        addNote(db, "session", { sessionId, content: "Persist me until clearSession runs." });
        const updatedMeta = getOrCreateSessionMeta(db, sessionId);
        //#then
        expect(initialMeta.counter).toBe(0);
        expect(updatedMeta.counter).toBe(7);
        expect(updatedMeta.lastNudgeTokens).toBe(20_000);
        expect(updatedMeta.lastNudgeBand).toBe("near");
        expect(updatedMeta.isSubagent).toBe(true);
        updateSessionMeta(db, sessionId, { lastNudgeBand: null });
        expect(getOrCreateSessionMeta(db, sessionId).lastNudgeBand).toBeNull();
        expect(acquireCompartmentLease(db, sessionId, "holder-before-delete")).not.toBeNull();
        clearSession(db, sessionId);
        expect(getTagsBySession(db, sessionId)).toEqual([]);
        expect(isCompartmentLeaseHeld(db, sessionId, "holder-before-delete")).toBe(false);
        expect(getSessionNotes(db, sessionId)).toEqual([]);
        closeQuietly(db);
    });

    it("clears recomp promotion m0/m1 cache and visible memory ids", () => {
        //#given
        const db = makeMemoryDatabase();
        const sessionId = "ses-recomp-cache";
        getOrCreateSessionMeta(db, sessionId);
        patchSessionMeta(db, sessionId, {
            memory_block_cache: "<memory>stale</memory>",
            memory_block_ids: "mem-1,mem-2",
            memory_block_count: 2,
        });
        saveRecompStagingPass(
            db,
            sessionId,
            1,
            [
                {
                    sequence: 0,
                    startMessage: 0,
                    endMessage: 1,
                    startMessageId: "m-0",
                    endMessageId: "m-1",
                    title: "fresh",
                    content: "fresh compartment",
                },
            ],
            [{ category: "Fact", content: "fresh fact" }],
        );

        //#when
        const promoted = promoteRecompStaging(db, sessionId);

        //#then
        expect(promoted?.compartments).toHaveLength(1);
        const row = db
            .prepare(
                `SELECT COALESCE((SELECT value FROM session_render_cache WHERE session_id = session_meta.session_id AND cache_key = 'memory_block_cache'), '') AS cache,
                    ${sessionMetaCollectionSelect("memory_block_ids", "ids", db)},
                    memory_block_count AS count
                FROM session_meta WHERE session_id = ?`,
            )
            .get(sessionId) as { cache: string; ids: string; count: number };
        expect(row).toEqual({ cache: "", ids: "", count: 0 });
        closeQuietly(db);
    });
    it("stores and replaces session notes by session", () => {
        //#given
        const db = makeMemoryDatabase();
        const sessionId = "ses-notes";

        //#when
        addNote(db, "session", {
            sessionId,
            content: "Remember broad magic-context rename.",
        });
        addNote(db, "session", { sessionId, content: "Keep historian notes terse." });

        //#then
        expect(getSessionNotes(db, sessionId).map((note) => note.content)).toEqual([
            "Remember broad magic-context rename.",
            "Keep historian notes terse.",
        ]);

        //#when
        replaceAllSessionNotes(db, sessionId, ["Keep historian notes very terse."]);

        //#then
        expect(getSessionNotes(db, sessionId).map((note) => note.content)).toEqual([
            "Keep historian notes very terse.",
        ]);

        //#when
        replaceAllSessionNotes(db, sessionId, []);

        //#then
        expect(getSessionNotes(db, sessionId)).toEqual([]);
        closeQuietly(db);
    });

    it("stores note-nudge anchors append-only and prunes by visible message ids", () => {
        //#given
        const db = makeMemoryDatabase();
        const sessionId = "ses-anchor";

        //#when
        expect(appendNoteNudgeAnchor(db, sessionId, "m1", "text-1")).toBe(true);
        expect(appendNoteNudgeAnchor(db, sessionId, "m1", "text-1")).toBe(true);
        expect(appendNoteNudgeAnchor(db, sessionId, "m1", "different")).toBe(true);
        expect(appendNoteNudgeAnchor(db, sessionId, "m2", "text-2")).toBe(true);

        //#then
        expect(getNoteNudgeAnchors(db, sessionId)).toEqual([
            { messageId: "m1", text: "text-1" },
            { messageId: "m2", text: "text-2" },
        ]);
        expect(pruneNoteNudgeAnchors(db, sessionId, new Set(["m2"]))).toBe(1);
        expect(getNoteNudgeAnchors(db, sessionId)).toEqual([{ messageId: "m2", text: "text-2" }]);
        expect(removeNoteNudgeAnchorByMessageId(db, sessionId, "m2")).toBe(true);
        expect(getNoteNudgeAnchors(db, sessionId)).toEqual([]);
        closeQuietly(db);
    });

    it("stores auto-search decisions with stored-entry already-present semantics", () => {
        //#given
        const db = makeMemoryDatabase();
        const sessionId = "ses-auto-decision";
        const first = { messageId: "m1", decision: "hint" as const, text: "STORED" };

        //#when / then
        expect(appendAutoSearchHintDecision(db, sessionId, first)).toEqual({
            ok: true,
            kind: "appended",
            decision: first,
        });
        expect(
            appendAutoSearchHintDecision(db, sessionId, {
                messageId: "m1",
                decision: "no-hint",
                reason: "stacked",
            }),
        ).toEqual({ ok: true, kind: "already-present", decision: first });
        expect(
            appendAutoSearchHintDecision(db, sessionId, {
                messageId: "m2",
                decision: "no-hint",
                reason: "below-threshold",
            }),
        ).toEqual({
            ok: true,
            kind: "appended",
            decision: { messageId: "m2", decision: "no-hint", reason: "below-threshold" },
        });
        expect(getAutoSearchHintDecisions(db, sessionId)).toEqual([
            first,
            { messageId: "m2", decision: "no-hint", reason: "below-threshold" },
        ]);
        expect(removeAutoSearchHintDecisionByMessageId(db, sessionId, "m1")).toBe(true);
        expect(getAutoSearchHintDecisions(db, sessionId)).toEqual([
            { messageId: "m2", decision: "no-hint", reason: "below-threshold" },
        ]);
        expect(removeAutoSearchHintDecisionByMessageId(db, sessionId, "m2")).toBe(true);
        expect(getAutoSearchHintDecisions(db, sessionId)).toEqual([]);
        closeQuietly(db);
    });

    it("recovers from malformed sticky-injection JSON", () => {
        //#given
        const db = makeMemoryDatabase();
        seedSessionMeta(db, {
            session_id: "ses-bad-json",
            note_nudge_anchors: "not-json",
            auto_search_hint_decisions: "{}",
        });

        //#then
        expect(getNoteNudgeAnchors(db, "ses-bad-json")).toEqual([]);
        expect(getAutoSearchHintDecisions(db, "ses-bad-json")).toEqual([]);
        closeQuietly(db);
    });

    it("prunes only proven retired auto-search ids and preserves hidden live decisions", () => {
        const db = makeMemoryDatabase();
        const sessionId = "ses-auto-retired";
        const entries = ["compacted", "live", "hidden-branch"].map((messageId) => ({
            messageId,
            decision: "no-hint" as const,
            reason: "error" as const,
        }));
        try {
            for (const entry of entries) appendAutoSearchHintDecision(db, sessionId, entry);
            expect(pruneAutoSearchHintDecisions(db, sessionId, new Set())).toBe(0);
            expect(pruneAutoSearchHintDecisions(db, sessionId, new Set(["compacted"]))).toBe(1);
            expect(getAutoSearchHintDecisions(db, sessionId)).toEqual(entries.slice(1));
            expect(pruneAutoSearchHintDecisions(db, sessionId, new Set(["compacted"]))).toBe(0);
        } finally {
            closeQuietly(db);
        }
    });

    it("session clear retires auto-search decisions without clearing another session", () => {
        const db = makeMemoryDatabase();
        const decision = { messageId: "served", decision: "hint" as const, text: "cached hint" };
        try {
            appendAutoSearchHintDecision(db, "cleared", decision);
            appendAutoSearchHintDecision(db, "retained", decision);
            rememberUnpublishedAutoSearchNoHint("cleared", "unpublished", "error");
            rememberUnpublishedAutoSearchNoHint("retained", "unpublished", "error");
            clearSession(db, "cleared");
            expect(getUnpublishedAutoSearchNoHint("cleared", "unpublished")).toBeUndefined();
            expect(getUnpublishedAutoSearchNoHint("retained", "unpublished")).toBe("error");
            expect(getAutoSearchHintDecisions(db, "cleared")).toEqual([]);
            expect(getAutoSearchHintDecisions(db, "retained")).toEqual([decision]);
        } finally {
            clearUnpublishedAutoSearchNoHints("cleared");
            clearUnpublishedAutoSearchNoHints("retained");
            closeQuietly(db);
        }
    });

    it("direct seeding and out-of-row appends replay the same compact hint decisions", () => {
        const db = makeMemoryDatabase();
        try {
            const entries: AutoSearchHintDecision[] = [
                { messageId: "hint", decision: "hint", text: "cached hint" },
                { messageId: "omission", decision: "no-hint", reason: "empty" },
            ];
            seedAutoSearchHintDecisions(db, "seeded", entries);
            for (const entry of entries)
                expect(appendAutoSearchHintDecision(db, "appended", entry).ok).toBe(true);
            const readStored = db.prepare(
                `SELECT ${sessionMetaCollectionSelect("auto_search_hint_decisions", "decisions", db)}
                   FROM session_meta WHERE session_id = ?`,
            );
            const seeded = readStored.get("seeded") as { decisions: string };
            const appended = readStored.get("appended") as { decisions: string };
            expect(seeded.decisions).toBe(stableStringify(entries));
            expect(appended.decisions).toBe(seeded.decisions);
            expect(getAutoSearchHintDecisions(db, "appended")).toEqual(
                getAutoSearchHintDecisions(db, "seeded"),
            );
        } finally {
            closeQuietly(db);
        }
    });

    it("preserves non-ASCII hint decisions at the UTF-8 size boundary", () => {
        const db = makeMemoryDatabase();
        try {
            const hint = { messageId: "u1", decision: "hint" as const, text: "résumé 節 🍎" };
            const step = 8 * 1024;
            const baseBytes = Buffer.byteLength(stableStringify([hint]));
            hint.text += "x".repeat(step - baseBytes);
            expect(appendAutoSearchHintDecision(db, "utf8-hint", hint).ok).toBe(true);
            const row = db
                .prepare(
                    `SELECT ${sessionMetaCollectionSelect("auto_search_hint_decisions", "value", db)} FROM session_meta WHERE session_id = ?`,
                )
                .get("utf8-hint") as { value: string };
            expect(Buffer.byteLength(row.value)).toBe(step);
            expect(row.value).toBe(stableStringify([hint]));
        } finally {
            closeQuietly(db);
        }
    });

    it("stores note nudge anchors as compact JSON", () => {
        const db = makeMemoryDatabase();
        try {
            expect(appendNoteNudgeAnchor(db, "compact-anchor", "u1", "Read the note.")).toBe(true);
            const row = db
                .prepare(
                    `SELECT ${sessionMetaCollectionSelect("note_nudge_anchors", "value", db)} FROM session_meta WHERE session_id = ?`,
                )
                .get("compact-anchor") as { value: string };
            expect(row.value).toBe(stableStringify([{ messageId: "u1", text: "Read the note." }]));
        } finally {
            closeQuietly(db);
        }
    });

    it("busting cleanup caps only hidden omissions and preserves visible decisions", () => {
        const db = makeMemoryDatabase();
        const sessionId = "ses-hidden-omission-cap";
        try {
            const visibleHint = {
                messageId: "visible-hint",
                decision: "hint" as const,
                text: "cached hint",
            };
            const visibleOmission = {
                messageId: "visible-omission",
                decision: "no-hint" as const,
                reason: "error" as const,
            };
            const hiddenHint = {
                messageId: "hidden-hint",
                decision: "hint" as const,
                text: "restorable hint",
            };
            // Each append rewrites the entire list. Seed it once to exercise retirement.
            const hiddenOmissions = Array.from(
                { length: 2500 },
                (_, index): AutoSearchHintDecision => ({
                    messageId: `hidden-${index}`,
                    decision: "no-hint",
                    reason: index % 2 ? "timeout" : "empty",
                }),
            );
            seedAutoSearchHintDecisions(db, sessionId, [
                visibleHint,
                visibleOmission,
                hiddenHint,
                ...hiddenOmissions,
            ]);
            expect(
                flushAutoSearchHintDecisionRetirement(
                    db,
                    sessionId,
                    new Set(["visible-hint", "visible-omission"]),
                ),
            ).toBe(503);
            const kept = getAutoSearchHintDecisions(db, sessionId);
            expect(kept).toHaveLength(2000);
            expect(kept.slice(0, 3)).toEqual([visibleHint, visibleOmission, hiddenHint]);
            expect(kept[3]?.messageId).toBe("hidden-503");
            expect(kept.at(-1)?.messageId).toBe("hidden-2499");
        } finally {
            closeQuietly(db);
        }
    });

    it("stores smart notes in the unified notes table and filters by status", () => {
        //#given
        const db = makeMemoryDatabase();
        const smartNote = addNote(db, "smart", {
            content: "Surface the release checklist when CI stabilizes.",
            projectPath: "git:test-project",
            sessionId: "ses-smart",
            surfaceCondition: "When CI is green on main",
        });

        //#then
        expect(getPendingSmartNotes(db, "git:test-project").map((note) => note.id)).toEqual([
            smartNote.id,
        ]);

        //#when
        const updated = updateNote(
            db,
            smartNote.id,
            {
                content: "Surface the release checklist when release CI stabilizes.",
                surfaceCondition: "When release CI is green on main",
            },
            { sessionId: "ses-smart", projectPath: "git:test-project" },
        );
        markNoteReady(db, smartNote.id, "release CI is green on main");

        //#then
        expect(updated?.content).toBe("Surface the release checklist when release CI stabilizes.");
        expect(getSmartNotes(db, "git:test-project", "ready")[0]?.readyReason).toBe(
            "release CI is green on main",
        );

        //#when
        dismissNote(db, smartNote.id, { sessionId: "ses-smart", projectPath: "git:test-project" });

        //#then
        expect(getSmartNotes(db, "git:test-project")).toEqual([]);
        closeQuietly(db);
    });

    it("round-trips authoring-time provider compilation columns", () => {
        const db = makeMemoryDatabase();
        const compiledConfig = JSON.stringify({
            kind: "path_exists",
            path: "/workspace/future.json",
            resolved_path_exists: false,
        });

        const note = addNote(db, "smart", {
            content: "Surface the generated artifact.",
            projectPath: "git:test-project",
            sessionId: "ses-compiled-note",
            surfaceCondition: "when path /workspace/future.json exists",
            compiledProvider: "local-fs",
            compiledConfig,
            compiledAt: 1_786_320_000_000,
            compileStatus: "compiled",
        });

        expect(note).toMatchObject({
            compiledProvider: "local-fs",
            compiledConfig,
            compiledAt: 1_786_320_000_000,
            compileStatus: "compiled",
        });
        expect(getPendingSmartNotes(db, "git:test-project")[0]).toMatchObject({
            compiledProvider: "local-fs",
            compiledConfig,
            compiledAt: 1_786_320_000_000,
            compileStatus: "compiled",
        });
        closeQuietly(db);
    });

    it("resets smart-note readiness when the surface condition changes", () => {
        //#given
        const db = makeMemoryDatabase();
        const smartNote = addNote(db, "smart", {
            content: "Surface release checklist when CI stabilizes.",
            projectPath: "git:test-project",
            sessionId: "ses-smart-reset",
            surfaceCondition: "When CI is green on main",
        });
        markNoteReady(db, smartNote.id, "CI is green on main");
        expect(getSmartNotes(db, "git:test-project", "ready").map((note) => note.id)).toEqual([
            smartNote.id,
        ]);

        //#when
        const updated = updateNote(
            db,
            smartNote.id,
            { surfaceCondition: "When the release tag is published" },
            { sessionId: "ses-smart-reset", projectPath: "git:test-project" },
        );

        //#then
        expect(updated?.status).toBe("pending");
        expect(updated?.readyAt).toBeNull();
        expect(updated?.readyReason).toBeNull();
        expect(updated?.lastCheckedAt).toBeNull();
        expect(getSmartNotes(db, "git:test-project", "ready")).toEqual([]);
        expect(getPendingSmartNotes(db, "git:test-project").map((note) => note.id)).toEqual([
            smartNote.id,
        ]);
        closeQuietly(db);
    });

    it("escapes XML-sensitive compartment body content", () => {
        const block = buildCompartmentBlock(
            [
                {
                    id: 1,
                    sessionId: "ses-1",
                    sequence: 1,
                    title: "Title",
                    content: "Keep <instruction> & <magic-context> safe.",
                    startMessage: 1,
                    endMessage: 2,
                    startMessageId: "m1",
                    endMessageId: "m2",
                    createdAt: Date.now(),
                },
            ],
            [
                {
                    id: 1,
                    sessionId: "ses-1",
                    category: "USER_DIRECTIVES",
                    content: "Don't drop Sam's <ctx_reduce> note & rationale.",
                    createdAt: Date.now(),
                    updatedAt: Date.now(),
                },
            ],
        );

        expect(block).toContain("Keep &lt;instruction&gt; &amp; &lt;magic-context&gt; safe.");
        expect(block).toContain("Don't drop Sam's &lt;ctx_reduce&gt; note &amp; rationale.");
    });

    it("throws when storage operations fail", () => {
        //#given
        const failingDb = {
            prepare: () => {
                throw new Error("boom");
            },
        } as unknown as Database;
        //#when + #then
        expect(() => insertTag(failingDb, "ses-x", "m", "message", 1, 1)).toThrow("boom");
        expect(() => updateTagStatus(failingDb, "ses-x", 1, "dropped")).toThrow("boom");
        expect(() => getTagsBySession(failingDb, "ses-x")).toThrow("boom");
        expect(() => getTagById(failingDb, "ses-x", 1)).toThrow("boom");
        expect(() => queuePendingOp(failingDb, "ses-x", 1, "drop")).toThrow("boom");
        expect(() => getPendingOps(failingDb, "ses-x")).toThrow("boom");
        expect(() => clearPendingOps(failingDb, "ses-x")).toThrow("boom");
        expect(() => removePendingOp(failingDb, "ses-x", 1)).toThrow("boom");
        expect(() => getOrCreateSessionMeta(failingDb, "ses-x")).toThrow("boom");
        expect(() => updateSessionMeta(failingDb, "ses-x", { counter: 1 })).toThrow();
        expect(() => clearSession(failingDb, "ses-x")).toThrow();
        expect(() => getTopNBySize(failingDb, "ses-x", 2)).toThrow("boom");
    });

    it("fails closed in openDatabase when file path setup fails (no in-memory fallback)", () => {
        //#given
        const dataHome = useTempDataHome("context-storage-fail-closed-");
        // Force mkdirSync to fail by creating a file at one of the expected
        // parent directories (cortexkit). The new shared path is
        // <dataHome>/cortexkit/magic-context/, so blocking the cortexkit
        // segment forces openDatabase() into its fail-closed branch.
        writeFileSync(join(dataHome, "cortexkit"), "not-a-directory", "utf-8");
        //#when/#then
        // openDatabase MUST throw — no silent in-memory fallback. See storage-db.ts.
        expect(() => openDatabase()).toThrow(/storage unavailable/i);
        // closeDatabase must remain safe even when no DB ever opened.
        expect(() => closeDatabase()).not.toThrow();
    });

    it("filters out malformed rows from getPendingOps", () => {
        //#given
        const db = makeMemoryDatabase();
        queuePendingOp(db, "ses-bad", 1, "drop");
        db.prepare(
            "INSERT INTO pending_ops (session_id, tag_id, operation, queued_at) VALUES (?, ?, NULL, ?)",
        ).run("ses-bad", 2, Date.now());
        //#when
        const ops = getPendingOps(db, "ses-bad");
        //#then
        expect(ops).toHaveLength(1);
        expect(ops[0].operation).toBe("drop");
        closeQuietly(db);
    });

    it("filters out malformed rows from getTagsBySession and getTopNBySize", () => {
        //#given
        const db = makeMemoryDatabase();
        insertTag(db, "ses-bad", "m-1", "message", 100, 1);
        db.prepare(
            "INSERT INTO tags (session_id, message_id, type, byte_size, tag_number) VALUES (?, NULL, ?, ?, NULL)",
        ).run("ses-bad", "message", 200);
        //#when
        const tags = getTagsBySession(db, "ses-bad");
        const top = getTopNBySize(db, "ses-bad", 10);
        //#then
        expect(tags).toHaveLength(1);
        expect(tags[0].messageId).toBe("m-1");
        expect(top).toHaveLength(1);
        closeQuietly(db);
    });

    it("returns defaults for malformed session meta row", () => {
        //#given
        const db = makeMemoryDatabase();
        db.prepare(
            "INSERT INTO session_meta (session_id, last_response_time, cache_ttl, counter, last_nudge_tokens, last_nudge_band, last_transform_error, is_subagent) VALUES (?, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
        ).run("ses-bad");
        //#when
        const meta = getOrCreateSessionMeta(db, "ses-bad");
        //#then
        expect(meta.sessionId).toBe("ses-bad");
        expect(meta.counter).toBe(0);
        expect(meta.cacheTtl).toBe("5m");
        closeQuietly(db);
    });

    it("preserves numeric columns when text columns are NULL (regression: cache bust cascade)", () => {
        //#given
        // Simulates an older row seeded before ensureColumn added last_transform_error
        // with a DEFAULT. SQLite sets existing rows to NULL, not the default, so the
        // text column is NULL but the numeric columns (last_response_time,
        // last_context_percentage, etc.) carry real cumulative state.
        // Pre-fix: validator rejected the row, getOrCreateSessionMeta returned
        // defaults with lastResponseTime=0, scheduler thought TTL had elapsed on
        // every pass, applyPendingOperations re-ran forever, and each execute
        // mutation busted cache.
        const db = makeMemoryDatabase();
        const realResponseTime = 1_700_000_000_000;
        // First seed the row so subsequent UPDATE matches.
        db.prepare(
            `INSERT INTO session_meta (session_id, last_response_time, cache_ttl, counter)
             VALUES (?, ?, '59m', 42)`,
        ).run("ses-nullish", realResponseTime);
        db.prepare(
            `UPDATE session_meta SET
                last_response_time = ?,
                cache_ttl = '59m',
                counter = 42,
                last_nudge_tokens = 100,
                last_context_percentage = 25.5,
                last_input_tokens = 250000,
                last_transform_error = NULL
             WHERE session_id = ?`,
        ).run(realResponseTime, "ses-nullish");

        //#when
        const meta = getOrCreateSessionMeta(db, "ses-nullish");

        //#then — real cumulative state must survive, not be reset to defaults
        expect(meta.sessionId).toBe("ses-nullish");
        expect(meta.lastResponseTime).toBe(realResponseTime);
        expect(meta.cacheTtl).toBe("59m");
        expect(meta.counter).toBe(42);
        expect(meta.lastContextPercentage).toBe(25.5);
        expect(meta.lastInputTokens).toBe(250000);
        expect(meta.lastTransformError).toBeNull();
        closeQuietly(db);
    });

    it("getTopNBySize only returns tags with active status", () => {
        //#given
        const db = makeMemoryDatabase();
        const activeTag = insertTag(db, "ses-filter", "m-1", "message", 500, 1);
        const droppedTag = insertTag(db, "ses-filter", "m-2", "tool", 300, 2);
        updateTagStatus(db, "ses-filter", droppedTag, "dropped");
        //#when
        const top = getTopNBySize(db, "ses-filter", 10);
        //#then
        expect(top).toHaveLength(1);
        expect(top[0].tagNumber).toBe(activeTag);
        expect(top[0].status).toBe("active");
        closeQuietly(db);
    });
    it("prevents stale holders from republishing after clearSession deletes the lease", () => {
        //#given
        const db = makeMemoryDatabase();
        const sessionId = "ses-stale-after-delete";
        const holderId = "holder-before-delete";
        expect(acquireCompartmentLease(db, sessionId, holderId)).not.toBeNull();

        //#when
        clearSession(db, sessionId);
        const published = replaceAllCompartmentStateAndBumpDepth(
            db,
            holderId,
            sessionId,
            [
                {
                    sequence: 0,
                    startMessage: 1,
                    endMessage: 2,
                    startMessageId: "m-1",
                    endMessageId: "m-2",
                    title: "ghost",
                    content: "should not publish",
                },
            ],
            [{ category: "Fact", content: "ghost fact" }],
            1,
            2,
        );

        //#then
        expect(published).toBe(false);
        expect(getCompartments(db, sessionId)).toEqual([]);
        closeQuietly(db);
    });
});
