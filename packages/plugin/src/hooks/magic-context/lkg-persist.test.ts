import { Database as BunDatabase } from "bun:sqlite";
import { describe, expect, it, spyOn } from "bun:test";
import { join } from "node:path";
import {
    LKG_SLOT_CHUNKS_DDL,
    LKG_SLOTS_DDL,
} from "../../features/magic-context/migration-v94-write-split";
import {
    isRustMarkerAdmissionFenced,
    setRustMarkerAdmissionFence,
} from "../../features/magic-context/storage-replay-document";
import type { Database } from "../../shared/sqlite";
import { createTestTempDir } from "../../shared/test-temp-dir";
import {
    clearPersistedLkgSlot,
    drainStaleLkgSlots,
    loadPersistedLkgSlot,
    pruneStaleLkgSlots,
    saveLkgSlotToDb,
} from "./lkg-persist";
import type { LkgSlot } from "./lkg-slot";

function fixture(path = ":memory:"): { db: Database; raw: BunDatabase } {
    const raw = new BunDatabase(path);
    raw.exec(`${LKG_SLOTS_DDL} ${LKG_SLOT_CHUNKS_DDL}
        CREATE TABLE session_meta (session_id TEXT PRIMARY KEY, trailing_blank_decisions TEXT DEFAULT '');
        CREATE TABLE session_projects (session_id TEXT, updated_at INTEGER);`);
    return { db: raw as unknown as Database, raw };
}

const slot: LkgSlot = {
    jsonPrefix: '[{"text":"one"}]',
    inputIdSeq: ["m1"],
    inputContentDigests: ["digest"],
    lastInputMessageId: "m1",
    modelKey: "model",
    providerKey: "provider",
    capturedAt: 1,
};

describe("LKG durable write discipline", () => {
    it("metadata preparation failure retains the durable request without publishing Pi metadata", () => {
        const { db, raw } = fixture();
        try {
            expect(saveLkgSlotToDb(db, "ses", slot)).toBe(true);
            const failure = new Error("metadata preparation failed");
            let serializations = 0;
            const digests = [...slot.inputContentDigests];
            Object.defineProperty(digests, "toJSON", {
                value: () => {
                    serializations++;
                    throw failure;
                },
            });
            let published = false;
            const replacement = {
                ...slot,
                jsonPrefix: '[{"text":"two"}]',
                inputContentDigests: digests,
            };
            expect(() =>
                saveLkgSlotToDb(db, "ses", replacement, () => {
                    published = true;
                }),
            ).toThrow(failure);
            expect(serializations).toBe(1);
            expect(published).toBe(false);
            expect(raw.inTransaction).toBe(false);
            expect(loadPersistedLkgSlot(db, "ses")).toEqual(slot);
        } finally {
            raw.close();
        }
    });

    it("propagates a marker admission read error on an unchanged save", () => {
        const { db, raw } = fixture();
        const sessionId = "ses-fence-read-error";
        try {
            expect(saveLkgSlotToDb(db, sessionId, slot)).toBe(true);
            raw.query("INSERT INTO session_meta VALUES (?, ?)").run(sessionId, "{}");
            setRustMarkerAdmissionFence(db, sessionId, true);
            raw.query(
                "UPDATE session_meta SET trailing_blank_decisions = ? WHERE session_id = ?",
            ).run("{", sessionId);
            expect(() => saveLkgSlotToDb(db, sessionId, slot)).toThrow("malformed JSON");
            expect(raw.inTransaction).toBe(false);
        } finally {
            raw.query(
                "UPDATE session_meta SET trailing_blank_decisions = ? WHERE session_id = ?",
            ).run("{}", sessionId);
            setRustMarkerAdmissionFence(db, sessionId, false);
            raw.close();
        }
    });

    const fingerprintCases: [string, Partial<LkgSlot>][] = [
        ["input ids in the Pi envelope", { inputIdSeq: ["other", "m2"] }],
        ["Pi output ownership", { piOutputEntryIds: ["m1"] }],
        ["input digests", { inputContentDigests: ["other", "digest-2"] }],
        ["input signatures", { inputContentSignatures: ["other", "signature-2"] }],
        ["model", { modelKey: "other" }],
        ["provider", { providerKey: "other" }],
    ];
    it.each(fingerprintCases)("rewrites the slot after a change to %s", (_, change) => {
        const { db, raw } = fixture();
        const original: LkgSlot = {
            ...slot,
            inputIdSeq: ["m1", "m2"],
            inputContentDigests: ["digest", "digest-2"],
            inputContentSignatures: ["signature", "signature-2"],
            lastInputMessageId: "m2",
            piOutputEntryIds: ["m2"],
        };
        const changed = { ...original, ...change };
        try {
            expect(saveLkgSlotToDb(db, "ses", original)).toBe(true);
            expect(loadPersistedLkgSlot(db, "ses")).toEqual(original);
            expect(saveLkgSlotToDb(db, "ses", changed)).toBe(true);
            expect(loadPersistedLkgSlot(db, "ses")).toEqual(changed);
        } finally {
            raw.close();
        }
    });

    it("serializes the incoming and stored digests once each on an unchanged save", () => {
        const { db, raw } = fixture();
        try {
            expect(saveLkgSlotToDb(db, "ses", slot)).toBe(true);
            const changes = raw.query("SELECT total_changes() AS count");
            const before = changes.get();
            const stringify = spyOn(JSON, "stringify");
            try {
                expect(saveLkgSlotToDb(db, "ses", slot)).toBe(true);
                const digests = stringify.mock.calls.flatMap(([value]) => {
                    if (!Array.isArray(value)) return [];
                    const values = value[0] === "digest" ? [value] : value;
                    return values.filter((entry) => Array.isArray(entry) && entry[0] === "digest");
                });
                const incoming = digests.filter((value) => value === slot.inputContentDigests);
                expect(incoming).toHaveLength(1);
                expect(digests.length - incoming.length).toBe(1);
            } finally {
                stringify.mockRestore();
            }
            expect(changes.get()).toEqual(before);
        } finally {
            raw.close();
        }
    });
    // Only the full-array Rust transform writes this fence, and no host runs it
    // any more. A fence left on disk by an earlier process has no adapter to
    // clear it, so it must not disable disk hydration for that session.
    it("hydrates a durable slot when the fence on disk was left by an earlier process", () => {
        const { db, raw } = fixture();
        try {
            expect(saveLkgSlotToDb(db, "ses-stale-fence", slot)).toBe(true);
            raw.query("INSERT INTO session_meta VALUES (?, ?)").run(
                "ses-stale-fence",
                '{"version":2,"trailingBlank":{},"rustMarkerAdmissionFence":true}',
            );
            expect(isRustMarkerAdmissionFenced(db, "ses-stale-fence")).toBe(false);
            expect(loadPersistedLkgSlot(db, "ses-stale-fence")?.jsonPrefix).toBe(slot.jsonPrefix);
        } finally {
            raw.close();
        }
    });
    it("does not hydrate a durable slot while marker rebuilding admission is fenced in this process", () => {
        const { db, raw } = fixture();
        try {
            expect(saveLkgSlotToDb(db, "ses-live-fence", slot)).toBe(true);
            raw.query("INSERT INTO session_meta VALUES (?, ?)").run(
                "ses-live-fence",
                '{"version":2,"trailingBlank":{}}',
            );
            setRustMarkerAdmissionFence(db, "ses-live-fence", true);
            expect(loadPersistedLkgSlot(db, "ses-live-fence")).toBeUndefined();
            setRustMarkerAdmissionFence(db, "ses-live-fence", false);
            expect(loadPersistedLkgSlot(db, "ses-live-fence")?.jsonPrefix).toBe(slot.jsonPrefix);
        } finally {
            raw.close();
        }
    });
    it("writes once for identical passes, but persists a one-byte change and a clear", () => {
        const { db, raw } = fixture();
        try {
            expect(saveLkgSlotToDb(db, "ses", slot)).toBe(true);
            const initial = raw.query("SELECT total_changes() AS count").get() as { count: number };
            for (let i = 0; i < 5; i++)
                expect(saveLkgSlotToDb(db, "ses", { ...slot, capturedAt: i + 2 })).toBe(true);
            expect(
                (raw.query("SELECT total_changes() AS count").get() as { count: number }).count,
            ).toBe(initial.count);
            const changed = { ...slot, jsonPrefix: '[{"text":"onf"}]' };
            expect(saveLkgSlotToDb(db, "ses", changed)).toBe(true);
            expect(loadPersistedLkgSlot(db, "ses")?.jsonPrefix).toBe(changed.jsonPrefix);
            // Two row changes: the prefix's only slice and the slot's metadata row.
            expect(
                (raw.query("SELECT total_changes() AS count").get() as { count: number }).count,
            ).toBe(initial.count + 2);
            clearPersistedLkgSlot(db, "ses");
            expect(saveLkgSlotToDb(db, "ses", changed)).toBe(true);
            expect(loadPersistedLkgSlot(db, "ses")?.jsonPrefix).toBe(changed.jsonPrefix);
        } finally {
            raw.close();
        }
    });

    it("rewrites the stored row if another connection changes it between identical saves", () => {
        const { dir, cleanup } = createTestTempDir("mc-lkg-external-write-");
        const path = join(dir, "context.db");
        const { db, raw } = fixture(path);
        const writer = new BunDatabase(path);
        try {
            expect(saveLkgSlotToDb(db, "ses", slot)).toBe(true);
            expect(
                writer
                    .query("UPDATE lkg_slots SET input_content_digests = ? WHERE session_id = ?")
                    .run('["external-digest"]', "ses").changes,
            ).toBe(1);
            expect(loadPersistedLkgSlot(db, "ses")?.inputContentDigests).toEqual([
                "external-digest",
            ]);
            expect(saveLkgSlotToDb(db, "ses", slot)).toBe(true);
            expect(loadPersistedLkgSlot(db, "ses")?.inputContentDigests).toEqual(["digest"]);
        } finally {
            writer.close();
            raw.close();
            cleanup();
        }
    });

    it("the dispose upsert replaces an older capture with one conditional row statement", () => {
        const { db, raw } = fixture();
        try {
            const latest = { ...slot, capturedAt: 2, jsonPrefix: '[{"text":"new"}]' };
            expect(saveLkgSlotToDb(db, "ses", slot)).toBe(true);
            const prepare = spyOn(db, "prepare");
            try {
                expect(saveLkgSlotToDb(db, "ses", latest, undefined, { onlyIfNewer: true })).toBe(
                    true,
                );
                const rowStatements = prepare.mock.calls
                    .map(([sql]) => sql)
                    .filter((sql) => /\blkg_slots\b/.test(sql));
                expect(rowStatements).toEqual([
                    expect.stringMatching(
                        /^INSERT INTO lkg_slots[\s\S]*WHERE lkg_slots\.captured_at < excluded\.captured_at$/,
                    ),
                ]);
            } finally {
                prepare.mockRestore();
            }
            expect(loadPersistedLkgSlot(db, "ses")).toEqual(latest);
        } finally {
            raw.close();
        }
    });

    it("the dispose upsert skips newer and same-time captures without touching their slices", () => {
        const { db, raw } = fixture();
        try {
            const saved = { ...slot, capturedAt: 2, jsonPrefix: '[{"text":"stored"}]' };
            expect(saveLkgSlotToDb(db, "ses", saved)).toBe(true);
            const changes = raw.query("SELECT total_changes() AS count");
            const before = changes.get();
            const prepare = spyOn(db, "prepare");
            try {
                expect(saveLkgSlotToDb(db, "ses", slot, undefined, { onlyIfNewer: true })).toBe(
                    true,
                );
                expect(
                    saveLkgSlotToDb(db, "ses", { ...slot, capturedAt: 2 }, undefined, {
                        onlyIfNewer: true,
                    }),
                ).toBe(true);
                const rowStatements = prepare.mock.calls
                    .map(([sql]) => sql)
                    .filter((sql) => /\blkg_slots\b/.test(sql));
                expect(rowStatements).toEqual([
                    expect.stringMatching(
                        /^INSERT INTO lkg_slots[\s\S]*WHERE lkg_slots\.captured_at < excluded\.captured_at$/,
                    ),
                    expect.stringMatching(
                        /^INSERT INTO lkg_slots[\s\S]*WHERE lkg_slots\.captured_at < excluded\.captured_at$/,
                    ),
                ]);
            } finally {
                prepare.mockRestore();
            }
            expect(changes.get()).toEqual(before);
            expect(loadPersistedLkgSlot(db, "ses")).toEqual(saved);
        } finally {
            raw.close();
        }
    });

    it("an ordinary save still replaces a different slot with an explicit earlier capture time", () => {
        const { db, raw } = fixture();
        try {
            expect(saveLkgSlotToDb(db, "ses", { ...slot, capturedAt: 2, jsonPrefix: "[]" })).toBe(
                true,
            );
            expect(saveLkgSlotToDb(db, "ses", slot)).toBe(true);
            expect(loadPersistedLkgSlot(db, "ses")).toEqual(slot);
        } finally {
            raw.close();
        }
    });

    it("bounds LKG pruning to 25 slices and resumes orphan cleanup without a replayable partial prefix", () => {
        const { db, raw } = fixture();
        try {
            saveLkgSlotToDb(db, "large-old", { ...slot, jsonPrefix: "x".repeat(60 * 65536) });
            const count = () =>
                (raw.query("SELECT COUNT(*) AS n FROM lkg_slot_chunks").get() as { n: number }).n;
            expect(count()).toBe(60);
            expect(pruneStaleLkgSlots(db, 20 * 86400000)).toBe(1);
            expect(count()).toBe(35);
            expect(loadPersistedLkgSlot(db, "large-old")).toBeUndefined();
            expect(pruneStaleLkgSlots(db, 20 * 86400000)).toBe(0);
            expect(count()).toBe(10);
            expect(pruneStaleLkgSlots(db, 20 * 86400000)).toBe(0);
            expect(count()).toBe(0);
        } finally {
            raw.close();
        }
    });

    it("drains orphan-only batches and multiple old slots within one tick", async () => {
        const { db, raw } = fixture();
        try {
            for (let i = 0; i < 3; i++)
                saveLkgSlotToDb(db, `large-old-${i}`, {
                    ...slot,
                    jsonPrefix: "x".repeat(60 * 65536),
                });
            expect(await drainStaleLkgSlots(db, 20 * 86400000)).toBe(3);
            expect(raw.query("SELECT COUNT(*) AS n FROM lkg_slot_chunks").get()).toEqual({ n: 0 });
        } finally {
            raw.close();
        }
    });

    it("prunes old slots but keeps recent captures and recent session bindings", () => {
        const { db, raw } = fixture();
        try {
            const now = 20 * 24 * 60 * 60 * 1000;
            saveLkgSlotToDb(db, "old", slot);
            saveLkgSlotToDb(db, "active", slot);
            saveLkgSlotToDb(db, "recent", { ...slot, capturedAt: now });
            raw.query("INSERT INTO session_projects VALUES (?, ?)").run("active", now);
            expect(pruneStaleLkgSlots(db, now)).toBe(1);
            expect(loadPersistedLkgSlot(db, "old")).toBeUndefined();
            expect(loadPersistedLkgSlot(db, "active")).toBeDefined();
            expect(loadPersistedLkgSlot(db, "recent")).toBeDefined();
            expect(saveLkgSlotToDb(db, "old", slot)).toBe(true);
            expect(loadPersistedLkgSlot(db, "old")).toBeDefined();
        } finally {
            raw.close();
        }
    });
});
