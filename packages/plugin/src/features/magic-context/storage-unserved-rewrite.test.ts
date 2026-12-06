/// <reference types="bun-types" />
import { afterEach, describe, expect, it } from "bun:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { Database } from "../../shared/sqlite";
import { cleanupTestTempDir, createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { closeDatabase, getOrCreateSessionMeta, openDatabase } from "./storage";
import { updateReplayDocument } from "./storage-replay-document";
import {
    raiseRewriteEpoch,
    readUnservedRewrite,
    recordServedRewriteEpoch,
    unservedRewriteFromRaw,
} from "./storage-unserved-rewrite";

const dirs: string[] = [];
const originalXdgDataHome = process.env.XDG_DATA_HOME;
afterEach(() => {
    closeDatabase();
    if (originalXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = originalXdgDataHome;
    for (const dir of dirs.splice(0)) cleanupTestTempDir(dir);
});

function database(): Database {
    const dir = createTestTempDirFromPath(join(tmpdir(), "mc-unserved-rewrite-"));
    dirs.push(dir);
    process.env.XDG_DATA_HOME = dir;
    const db = openDatabase();
    getOrCreateSessionMeta(db, "s");
    return db;
}

describe("unservedRewriteFromRaw", () => {
    it("owes nothing for a session without counters", () => {
        for (const raw of [null, undefined, "", JSON.stringify({ assistant: "keep" })])
            expect(unservedRewriteFromRaw(raw)).toEqual({
                rewriteEpoch: 0,
                servedEpoch: 0,
                owed: false,
                readable: true,
            });
        expect(unservedRewriteFromRaw(JSON.stringify({ version: 2, trailingBlank: {} })).owed).toBe(
            false,
        );
    });

    it("owes a release only while rewriteEpoch is greater than servedEpoch", () => {
        const raw = (rewriteEpoch: number, servedEpoch: number) =>
            JSON.stringify({ version: 2, trailingBlank: {}, rewriteEpoch, servedEpoch });
        expect(unservedRewriteFromRaw(raw(3, 2)).owed).toBe(true);
        expect(unservedRewriteFromRaw(raw(3, 3)).owed).toBe(false);
    });

    it("owes nothing for a document or counter it cannot read", () => {
        for (const raw of [
            "{not json",
            "[]",
            JSON.stringify({ version: 2, trailingBlank: {}, rewriteEpoch: "1" }),
            JSON.stringify({ version: 2, trailingBlank: {}, servedEpoch: -1 }),
            JSON.stringify({ version: 2, trailingBlank: {}, rewriteEpoch: 1.5 }),
        ])
            expect(unservedRewriteFromRaw(raw)).toMatchObject({ owed: false, readable: false });
    });
});

describe("raiseRewriteEpoch and recordServedRewriteEpoch", () => {
    it("raise opens a debt that only the raised value closes", () => {
        const db = database();
        expect(raiseRewriteEpoch(db, "s")).toBe(1);
        expect(readUnservedRewrite(db, "s")).toMatchObject({ rewriteEpoch: 1, owed: true });
        expect(recordServedRewriteEpoch(db, "s", 0)).toBe(true);
        expect(readUnservedRewrite(db, "s").owed).toBe(true);
        expect(recordServedRewriteEpoch(db, "s", 1)).toBe(true);
        expect(readUnservedRewrite(db, "s")).toMatchObject({
            rewriteEpoch: 1,
            servedEpoch: 1,
            owed: false,
        });
    });

    it("never lowers servedEpoch and never sets it above rewriteEpoch", () => {
        const db = database();
        raiseRewriteEpoch(db, "s");
        raiseRewriteEpoch(db, "s");
        recordServedRewriteEpoch(db, "s", 2);
        recordServedRewriteEpoch(db, "s", 1);
        expect(readUnservedRewrite(db, "s").servedEpoch).toBe(2);
        raiseRewriteEpoch(db, "s");
        recordServedRewriteEpoch(db, "s", 9);
        expect(readUnservedRewrite(db, "s")).toMatchObject({
            rewriteEpoch: 3,
            servedEpoch: 3,
            owed: false,
        });
    });

    it("keeps the other namespaces of the document", () => {
        const db = database();
        updateReplayDocument(db, "s", (doc) => {
            doc.version = 2;
            doc.piServedTagNumbers = [1, 2];
            return true;
        });
        raiseRewriteEpoch(db, "s");
        const row = db
            .prepare(
                "SELECT trailing_blank_decisions AS doc FROM session_meta WHERE session_id = ?",
            )
            .get("s") as { doc: string };
        expect(JSON.parse(row.doc)).toMatchObject({ piServedTagNumbers: [1, 2], rewriteEpoch: 1 });
    });

    it("writes nothing to a document with a malformed counter", () => {
        const db = database();
        updateReplayDocument(db, "s", (doc) => {
            doc.version = 2;
            doc.rewriteEpoch = "x";
            return true;
        });
        const raw = () =>
            (
                db
                    .prepare(
                        "SELECT trailing_blank_decisions AS doc FROM session_meta WHERE session_id = ?",
                    )
                    .get("s") as { doc: string }
            ).doc;
        const before = raw();
        expect(readUnservedRewrite(db, "s")).toMatchObject({ owed: false, readable: false });
        expect(raiseRewriteEpoch(db, "s")).toBeNull();
        expect(recordServedRewriteEpoch(db, "s", 1)).toBe(true);
        expect(raw()).toBe(before);
    });

    it("rolls back with the transaction it runs in", () => {
        const db = database();
        expect(() =>
            db
                .transaction(() => {
                    raiseRewriteEpoch(db, "s");
                    throw new Error("the save it records failed");
                })
                .immediate(),
        ).toThrow("the save it records failed");
        expect(readUnservedRewrite(db, "s").rewriteEpoch).toBe(0);
    });
});
