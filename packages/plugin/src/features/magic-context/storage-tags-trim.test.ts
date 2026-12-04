/// <reference types="bun-types" />

import { describe, expect, spyOn, test } from "bun:test";
import { Database } from "../../shared/sqlite";
import { markTagsCompactedByMessageIds } from "./storage-tags";

function fixture(): Database {
    const db = new Database(":memory:");
    db.exec(`CREATE TABLE tags (
        id INTEGER PRIMARY KEY, session_id TEXT, message_id TEXT,
        tool_owner_message_id TEXT, status TEXT,
        tag_number INTEGER GENERATED ALWAYS AS (id) VIRTUAL,
        UNIQUE(session_id, tag_number));
        CREATE INDEX idx_tags_session_message_id ON tags(session_id, message_id);
        CREATE TABLE pending_ops (session_id TEXT, tag_id INTEGER);
        CREATE INDEX idx_pending_ops_session_tag ON pending_ops(session_id, tag_id);`);
    return db;
}

function legacy(db: Database, session: string, ids: string[]): number {
    const update = db.prepare(`UPDATE tags SET status = 'compacted'
        WHERE session_id = ? AND status IN ('active', 'dropped')
        AND (message_id = ? OR message_id LIKE ? ESCAPE '\\'
            OR message_id LIKE ? ESCAPE '\\' OR tool_owner_message_id = ?) RETURNING id`);
    return db
        .transaction(() => {
            let count = 0;
            for (const id of new Set(ids)) {
                const escaped = id.replace(/[\\%_]/g, "\\$&");
                count += update.all(session, id, `${escaped}:p%`, `${escaped}:file%`, id).length;
            }
            return count;
        })
        .immediate();
}

describe("trimmed-message tag retirement", () => {
    test("protected trim discovery seeks only eligible tag numbers and preserves retired state", () => {
        const db = fixture();
        try {
            const insert = db.prepare(
                "INSERT INTO tags(id, session_id, message_id, status) VALUES (?, 's', ?, 'dropped')",
            );
            db.transaction(() => {
                for (let id = 1; id <= 70_000; id++) insert.run(id, id % 2 ? "root:p0" : "keep");
            })();
            const prepare = db.prepare.bind(db);
            let discoveries = 0;
            const intercept = spyOn(db, "prepare").mockImplementation((sql: string) => {
                if (sql.includes("WITH ids AS MATERIALIZED")) {
                    discoveries++;
                    const plan = prepare(`EXPLAIN QUERY PLAN ${sql}`).all(
                        '["root"]',
                        "s",
                        "[69999,70000]",
                        0,
                        0,
                    ) as Array<{ detail: string }>;
                    expect(plan.map((r) => r.detail).join(" | ")).toContain(
                        "session_id=? AND tag_number=?",
                    );
                }
                return prepare(sql);
            });
            try {
                expect(
                    markTagsCompactedByMessageIds(db, "s", ["root"], new Set([69_999, 70_000])),
                ).toBe(1);
                expect(discoveries).toBe(1);
                expect(prepare("SELECT id FROM tags WHERE status='compacted'").all()).toEqual([
                    { id: 69_999 },
                ]);
                expect(
                    prepare("SELECT COUNT(*) AS n FROM tags WHERE status='dropped'").get(),
                ).toEqual({ n: 69_999 });
            } finally {
                intercept.mockRestore();
            }
        } finally {
            db.close();
        }
    });

    test("discovers trimmed tags once and writes only matching tags as history doubles", () => {
        const run = (tagCount: number, idCount: number) => {
            const db = fixture();
            const matchingTagCount = idCount * 2;
            try {
                const insert = db.prepare(
                    "INSERT INTO tags(id, session_id, message_id, tool_owner_message_id, status) VALUES (?, 's', ?, ?, ?)",
                );
                db.transaction(() => {
                    for (let i = 0; i < tagCount; i++) {
                        insert.run(
                            i + 1,
                            i < matchingTagCount ? `m${i % idCount}:p0` : `keep${i}:p0`,
                            i < matchingTagCount ? `m${i % idCount}` : null,
                            i % 3 === 0 ? "compacted" : i % 3 === 1 ? "active" : "dropped",
                        );
                    }
                })();
                const prepare = db.prepare.bind(db);
                const work = { scans: 0, candidates: 0, updateCalls: 0 };
                const observe = spyOn(db, "prepare").mockImplementation((sql: string) => {
                    const stmt = prepare(sql);
                    if (sql.includes("WITH ids AS MATERIALIZED")) {
                        const all = stmt.all.bind(stmt);
                        stmt.all = (...args) => {
                            const rows = all(...args);
                            work.scans++;
                            work.candidates += rows.length;
                            return rows;
                        };
                    } else if (sql.includes("UPDATE tags SET status = 'compacted'")) {
                        const get = stmt.get.bind(stmt);
                        stmt.get = (...args) => {
                            work.updateCalls++;
                            return get(...args);
                        };
                    }
                    return stmt;
                });
                let changed: number;
                try {
                    changed = markTagsCompactedByMessageIds(
                        db,
                        "s",
                        Array.from({ length: idCount }, (_, i) => `m${i}`),
                    );
                } finally {
                    observe.mockRestore();
                }
                expect(changed).toBe(matchingTagCount - Math.ceil(matchingTagCount / 3));
                const states = db.prepare("SELECT status FROM tags ORDER BY id").all() as {
                    status: string;
                }[];
                expect(states.map((row) => row.status)).toEqual(
                    Array.from({ length: tagCount }, (_, i) =>
                        i < matchingTagCount || i % 3 === 0
                            ? "compacted"
                            : i % 3 === 1
                              ? "active"
                              : "dropped",
                    ),
                );
                expect(markTagsCompactedByMessageIds(db, "s", ["m1", "m1"])).toBe(0);
                return work;
            } finally {
                db.close();
            }
        };
        expect(run(50_000, 2_000)).toEqual({ scans: 1, candidates: 2_666, updateCalls: 2_666 });
        expect(run(100_000, 4_000)).toEqual({ scans: 1, candidates: 5_333, updateCalls: 5_333 });
    }, 600_000);

    test("matches legacy LIKE, exact-id and owner semantics, including nested delimiters", () => {
        for (const ids of [
            ["root", "a%_\\b", "MiXeD", "Ä", "", "owner", "root"],
            ["root:p0", "root:p0"],
            ["nul\0id"],
        ]) {
            const db = fixture();
            try {
                const values = [
                    "root",
                    "root:p",
                    "root:part",
                    "root:FILEanything",
                    "root:p0:file1",
                    "root:mc-text-v1:x",
                    "rootish:p0",
                    "a%_\\b:p0",
                    "axxb:p0",
                    "mixed:p0",
                    "mixed",
                    "Ä:p0",
                    "ä:p0",
                    ":p0",
                    "call-id",
                    "keep",
                    "root:p\0tail",
                    "root\0:p0",
                    "nul",
                    "NUL\0else",
                    "nul:p0",
                    null,
                ];
                const insert = db.prepare(
                    "INSERT INTO tags(id, session_id, message_id, tool_owner_message_id, status) VALUES (?, ?, ?, ?, ?)",
                );
                let id = 0;
                for (const session of ["old", "new", "other"]) {
                    for (const value of values) {
                        for (const status of ["active", "dropped", "compacted", "other"]) {
                            insert.run(
                                ++id,
                                session,
                                value,
                                value === "call-id" || value === null ? "owner" : null,
                                status,
                            );
                        }
                    }
                }
                const read = (session: string) =>
                    db
                        .prepare(
                            "SELECT message_id,tool_owner_message_id,status FROM tags WHERE session_id = ? ORDER BY id",
                        )
                        .all(session);
                const untouched = read("other");
                expect(markTagsCompactedByMessageIds(db, "new", ids)).toBe(legacy(db, "old", ids));
                expect(read("new")).toEqual(read("old"));
                expect(read("other")).toEqual(untouched);
                expect(markTagsCompactedByMessageIds(db, "new", ids)).toBe(0);
            } finally {
                db.close();
            }
        }
    });

    test("commits bounded batches and safely resumes after an interrupted batch", () => {
        const db = fixture();
        try {
            const insert = db.prepare(
                "INSERT INTO tags(id, session_id, message_id, tool_owner_message_id, status) VALUES (?, 's', 'root:p0', NULL, 'dropped')",
            );
            db.transaction(() => {
                for (let i = 1; i <= 1000; i++) insert.run(i);
            })();
            const exec = db.exec.bind(db);
            let begins = 0;
            const intercept = spyOn(db, "exec").mockImplementation((sql: string) => {
                if (sql === "BEGIN IMMEDIATE" && ++begins === 2)
                    throw new Error("interrupted batch");
                return exec(sql);
            });
            try {
                expect(() => markTagsCompactedByMessageIds(db, "s", ["root"])).toThrow(
                    "interrupted batch",
                );
            } finally {
                intercept.mockRestore();
            }
            const applied = (
                db.prepare("SELECT count(*) AS n FROM tags WHERE status = 'compacted'").get() as {
                    n: number;
                }
            ).n;
            expect(applied).toBeGreaterThan(0);
            expect(applied).toBeLessThanOrEqual(128);
            expect(markTagsCompactedByMessageIds(db, "s", ["root"])).toBe(1000 - applied);
            expect(markTagsCompactedByMessageIds(db, "s", ["root"])).toBe(0);
        } finally {
            db.close();
        }
    });

    test("does not retire tags retargeted between discovery and writer acquisition", () => {
        const db = fixture();
        try {
            db.exec(
                "INSERT INTO tags(id, session_id, message_id, tool_owner_message_id, status) VALUES (1, 's', 'root:p0', NULL, 'active')",
            );
            const exec = db.exec.bind(db);
            let retargeted = false;
            const intercept = spyOn(db, "exec").mockImplementation((sql: string) => {
                if (sql === "BEGIN IMMEDIATE" && !retargeted) {
                    retargeted = true;
                    exec("UPDATE tags SET message_id = 'keep:p0' WHERE id = 1");
                }
                return exec(sql);
            });
            try {
                expect(markTagsCompactedByMessageIds(db, "s", ["root"])).toBe(0);
            } finally {
                intercept.mockRestore();
            }
            expect(retargeted).toBe(true);
            expect(db.prepare("SELECT status FROM tags WHERE id = 1").get()).toEqual({
                status: "active",
            });
        } finally {
            db.close();
        }
    });
});
