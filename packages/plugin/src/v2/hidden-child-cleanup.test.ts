import { afterEach, beforeEach, expect, jest, test } from "bun:test";
import { Database } from "../shared/sqlite";
import { cleanupLegacyHiddenChildren } from "./hidden-child-cleanup";

const prefix = "opencode2_hidden_children:";
const completion = { key: "opencode2_hidden_children_cleanup_complete", value: "true" };
const fixedClock = { now: () => 0 };

beforeEach(() => jest.useFakeTimers());
afterEach(() => jest.useRealTimers());

const id = (index: number) => String(index).padStart(2, "0");
const readable = (index: number, child = id(index)) => ({
    key: `${prefix}${id(index)}`,
    value: JSON.stringify({ active: { historian: { id: child } } }),
});
const empty = (index: number) => ({ key: `${prefix}${id(index)}`, value: "{}" });
const unreadable = (index: number) => ({ key: `${prefix}${id(index)}`, value: ` {\n${index}` });

function fixture(rows: readonly { key: string; value: string }[]) {
    const db = new Database(":memory:");
    db.exec("CREATE TABLE schema_migrations_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)");
    const insert = db.prepare("INSERT INTO schema_migrations_meta VALUES (?, ?)");
    for (const row of rows) insert.run(row.key, row.value);
    return db;
}

const records = (db: Database) =>
    db.prepare("SELECT key, value FROM schema_migrations_meta ORDER BY key").all();

const put = (db: Database, { key, value }: ReturnType<typeof readable>) =>
    db.prepare("INSERT OR REPLACE INTO schema_migrations_meta VALUES (?, ?)").run(key, value);

function store() {
    const db = new Database(":memory:");
    db.exec("CREATE TABLE schema_migrations_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)");
    db.prepare("INSERT INTO schema_migrations_meta VALUES (?, ?)").run(
        "opencode2_hidden_children:old",
        JSON.stringify({
            version: 1,
            active: { historian: { id: "active" } },
            retired_children: [{ id: "retired" }, { id: "missing" }],
        }),
    );
    db.prepare("INSERT INTO schema_migrations_meta VALUES (?, ?)").run(
        "opencode2XhiddenYchildren:unrelated",
        JSON.stringify({ active: { historian: { id: "unrelated" } } }),
    );
    return db;
}
const pending = (db: Database) =>
    db
        .prepare(
            "SELECT value FROM schema_migrations_meta WHERE key GLOB 'opencode2_hidden_children:*'",
        )
        .all();

test("legacy cleanup removes active and retired children idempotently and records completion once", async () => {
    const db = store();
    const removed: string[] = [];
    const logs: string[] = [];
    const removalLogs: string[] = [];
    const remove = async ({ sessionID }: { sessionID: string }) => {
        if (sessionID === "retired")
            expect(pending(db)).toEqual([
                {
                    value: JSON.stringify({
                        version: 1,
                        active: {},
                        retired_children: [{ id: "retired" }, { id: "missing" }],
                    }),
                },
            ]);
        removed.push(sessionID);
        if (sessionID === "missing") throw new Error("Session not found");
    };
    const note = (message: string) => {
        if (message.endsWith(" removed")) removalLogs.push(message);
        else logs.push(message);
    };
    try {
        await cleanupLegacyHiddenChildren(db, remove, note, fixedClock);
        expect(removed).toEqual(["active", "retired", "missing"]);
        expect(pending(db)).toEqual([]);
        expect(
            db
                .prepare(
                    "SELECT value FROM schema_migrations_meta WHERE key = 'opencode2_hidden_children_cleanup_complete'",
                )
                .get(),
        ).toEqual({ value: "true" });
        // Completion is a fence, not merely the absence of rows on a second scan.
        db.prepare("INSERT INTO schema_migrations_meta VALUES (?, ?)").run(
            "opencode2_hidden_children:after-completion",
            JSON.stringify({ active: { historian: { id: "late" } } }),
        );
        await cleanupLegacyHiddenChildren(db, remove, note, fixedClock);
        expect(removed).toHaveLength(3);
        expect(pending(db)).toHaveLength(1);
        expect(
            db
                .prepare(
                    "SELECT 1 AS retained FROM schema_migrations_meta WHERE key = 'opencode2XhiddenYchildren:unrelated'",
                )
                .get(),
        ).toEqual({ retained: 1 });
        expect(logs).toEqual([]);
        expect(removalLogs).toEqual([
            "[magic-context] legacy hidden child active removed",
            "[magic-context] legacy hidden child retired removed",
        ]);
    } finally {
        db.close();
    }
});

test("legacy cleanup is bounded per boot and resumes remaining children", async () => {
    const db = store();
    const removed: string[] = [];
    const remove = async ({ sessionID }: { sessionID: string }) => {
        removed.push(sessionID);
    };
    try {
        await cleanupLegacyHiddenChildren(db, remove, () => {}, { ...fixedClock, limit: 1 });
        expect(removed).toEqual(["active"]);
        expect(pending(db)).toHaveLength(1);
        await cleanupLegacyHiddenChildren(db, remove, () => {}, fixedClock);
        expect(removed).toEqual(["active", "retired", "missing"]);
        expect(pending(db)).toEqual([]);
    } finally {
        db.close();
    }
});

test("legacy cleanup retains timed out children for another boot", async () => {
    const db = store();
    const logs: string[] = [];
    try {
        const run = cleanupLegacyHiddenChildren(
            db,
            async () => new Promise(() => {}),
            (message) => logs.push(message),
            { ...fixedClock, limit: 1, timeoutMs: 5 },
        );
        jest.advanceTimersByTime(5);
        await run;
        expect(pending(db)).toHaveLength(1);
        expect(logs).toHaveLength(1);
        expect(logs[0]).toContain("timed out");
        await cleanupLegacyHiddenChildren(
            db,
            async () => {},
            () => {},
            fixedClock,
        );
        expect(pending(db)).toEqual([]);
    } finally {
        db.close();
    }
});

test("legacy cleanup respects a total boot budget even when many removals stall", async () => {
    const db = store();
    const removed: string[] = [];
    let now = 0;
    try {
        const run = cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                removed.push(sessionID);
                now = 100;
                await new Promise<void>(() => {});
            },
            () => {},
            { budgetMs: 100, now: () => now },
        );
        jest.advanceTimersByTime(1);
        await run;
        expect(removed).toEqual(["active"]);
        expect(pending(db)).toHaveLength(1);
    } finally {
        db.close();
    }
});

test("legacy cleanup passes a full unreadable page and leaves its bytes in place", async () => {
    const malformed = Array.from({ length: 25 }, (_, index) => unreadable(index));
    const db = fixture([...malformed, readable(25)]);
    const calls: string[] = [];
    const logs: string[] = [];
    const run = () =>
        cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                calls.push(sessionID);
            },
            (message) => logs.push(message),
            fixedClock,
        );
    try {
        await run();
        expect(calls).toEqual(["25"]);
        expect(records(db)).toEqual([...malformed, completion]);
        expect(logs.filter((line) => line.includes("cannot read"))).toEqual(
            malformed.map(
                ({ key }) => `[magic-context] legacy hidden-child cleanup cannot read ${key}`,
            ),
        );
        const completedLogs = [...logs];
        await run();
        expect(calls).toEqual(["25"]);
        expect(logs).toEqual(completedLogs);
    } finally {
        db.close();
    }
});

test("legacy cleanup skips unreadable records between valid records across three pages", async () => {
    const valid = new Set([0, 12, 25, 38, 50, 61]);
    const rows = Array.from({ length: 62 }, (_, index) =>
        valid.has(index) ? readable(index) : unreadable(index),
    );
    const db = fixture(rows);
    const calls: string[] = [];
    try {
        await cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                calls.push(sessionID);
            },
            () => {},
            fixedClock,
        );
        expect(calls).toEqual(["00", "12", "25", "38", "50", "61"]);
        expect(records(db)).toEqual([...rows.filter((_, index) => !valid.has(index)), completion]);
    } finally {
        db.close();
    }
});

test("legacy cleanup stops on page two at its deadline and a later call finishes", async () => {
    const malformed = Array.from({ length: 25 }, (_, index) => unreadable(index));
    const db = fixture([...malformed, readable(25), unreadable(26), readable(27)]);
    const calls: string[] = [];
    const logs: string[] = [];
    let now = 0;
    const run = () =>
        cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                calls.push(sessionID);
                if (sessionID === "25") now = 2000;
            },
            (message) => logs.push(message),
            { now: () => now },
        );
    try {
        await run();
        expect(calls).toEqual(["25"]);
        expect(logs.some((line) => line.includes(`cannot read ${prefix}26`))).toBe(false);
        expect(records(db)).toEqual([...malformed, unreadable(26), readable(27)]);
        await run();
        expect(calls).toEqual(["25", "27"]);
        expect(records(db)).toEqual([...malformed, unreadable(26), completion]);
    } finally {
        db.close();
    }
});

test("legacy cleanup leaves a failed readable record open and cleans later records", async () => {
    const malformed = Array.from({ length: 24 }, (_, index) => unreadable(index + 1));
    const db = fixture([readable(0), ...malformed, readable(25)]);
    const calls: string[] = [];
    try {
        await cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                calls.push(sessionID);
                if (sessionID === "00") throw new Error("removal unavailable");
            },
            () => {},
            fixedClock,
        );
        expect(calls).toEqual(["00", "25"]);
        expect(records(db)).toEqual([readable(0), ...malformed]);
    } finally {
        db.close();
    }
});

test("legacy cleanup marks an empty store complete without calling the host", async () => {
    const db = fixture([]);
    let calls = 0;
    try {
        await cleanupLegacyHiddenChildren(
            db,
            async () => {
                calls++;
            },
            () => {},
            fixedClock,
        );
        expect(calls).toBe(0);
        expect(records(db)).toEqual([completion]);
    } finally {
        db.close();
    }
});

test("legacy cleanup can mark completion at the exact removal limit", async () => {
    const rows = Array.from({ length: 25 }, (_, index) => readable(index));
    const db = fixture(rows);
    const calls: string[] = [];
    try {
        await cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                calls.push(sessionID);
            },
            () => {},
            fixedClock,
        );
        expect(calls).toEqual(rows.map(({ key }) => key.slice(prefix.length)));
        expect(records(db)).toEqual([completion]);
    } finally {
        db.close();
    }
});

test("legacy cleanup removes a trailing empty record at the removal limit", async () => {
    const children = Array.from({ length: 25 }, (_, index) => id(index));
    const db = fixture([
        {
            key: `${prefix}a`,
            value: JSON.stringify({ retired_children: children.map((id) => ({ id })) }),
        },
        { key: `${prefix}b`, value: '{"active":{},"retired_children":[]}' },
    ]);
    const calls: string[] = [];
    try {
        await cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                calls.push(sessionID);
            },
            () => {},
            fixedClock,
        );
        expect(calls).toEqual(children);
        expect(records(db)).toEqual([completion]);
    } finally {
        db.close();
    }
});

test("legacy cleanup marks completion when the last removal reaches the deadline", async () => {
    const db = fixture([readable(0)]);
    const calls: string[] = [];
    let now = 0;
    try {
        await cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                calls.push(sessionID);
                now = 2000;
            },
            () => {},
            { now: () => now },
        );
        expect(calls).toEqual(["00"]);
        expect(records(db)).toEqual([completion]);
    } finally {
        db.close();
    }
});

test("legacy cleanup matches master's per-start calls and rows for 60 single-child records", async () => {
    const rows = Array.from({ length: 60 }, (_, index) => readable(index));
    const unrelated = { key: "unrelated", value: "untouched" };
    const db = fixture([...rows, unrelated]);
    const baseline = [
        {
            calls: "00 01 02 03 04 05 06 07 08 09 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24",
            rows: [...rows.slice(25), unrelated],
        },
        {
            calls: "25 26 27 28 29 30 31 32 33 34 35 36 37 38 39 40 41 42 43 44 45 46 47 48 49",
            rows: [...rows.slice(50), unrelated],
        },
        { calls: "50 51 52 53 54 55 56 57 58 59", rows: [completion, unrelated] },
    ];
    try {
        for (const expected of baseline) {
            const calls: string[] = [];
            await cleanupLegacyHiddenChildren(
                db,
                async ({ sessionID }) => {
                    calls.push(sessionID);
                },
                () => {},
                fixedClock,
            );
            expect({ calls: calls.join(" "), rows: records(db) }).toEqual(expected);
        }
    } finally {
        db.close();
    }
});

test.each([
    { position: "behind the cursor", count: 26, removeIndex: 24, suffix: "00a" },
    { position: "beyond a fetched short page", count: 2, removeIndex: 1, suffix: "02" },
])("legacy cleanup does not mark over a record inserted $position", async (scenario) => {
    const { count, removeIndex, suffix } = scenario;
    const inserted = { ...readable(0, "inserted"), key: `${prefix}${suffix}` };
    const db = fixture(
        Array.from({ length: count }, (_, index) =>
            index === removeIndex ? readable(index) : empty(index),
        ),
    );
    const calls: string[] = [];
    const run = () =>
        cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                calls.push(sessionID);
                await Promise.resolve();
                if (sessionID === id(removeIndex)) put(db, inserted);
            },
            () => {},
            fixedClock,
        );
    try {
        await run();
        expect(calls).toEqual([id(removeIndex)]);
        expect(records(db)).toEqual([inserted]);
        await run();
        expect(calls).toEqual([id(removeIndex), "inserted"]);
        expect(records(db)).toEqual([completion]);
    } finally {
        db.close();
    }
});

test("legacy cleanup does not mark over a record written again at the cursor key", async () => {
    const replacement = readable(24, "replacement");
    const db = fixture([...Array.from({ length: 24 }, (_, index) => empty(index)), readable(24)]);
    const calls: string[] = [];
    const run = () =>
        cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                calls.push(sessionID);
            },
            () => {},
            fixedClock,
        );
    try {
        db.exec(`CREATE TRIGGER rewrite_cursor AFTER DELETE ON schema_migrations_meta
            WHEN OLD.key = '${replacement.key}' BEGIN
                INSERT INTO schema_migrations_meta VALUES (OLD.key, '${replacement.value}');
            END`);
        await run();
        expect(calls).toEqual(["24"]);
        expect(records(db)).toEqual([replacement]);
        db.exec("DROP TRIGGER rewrite_cursor");
        await run();
        expect(calls).toEqual(["24", "replacement"]);
        expect(records(db)).toEqual([completion]);
    } finally {
        db.close();
    }
});

test("legacy cleanup does not mark over a repaired unreadable record", async () => {
    const broken = unreadable(0);
    const repaired = readable(0, "repaired");
    const db = fixture([broken, readable(1)]);
    const calls: string[] = [];
    const logs: string[] = [];
    const run = () =>
        cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                calls.push(sessionID);
                if (sessionID === "01") put(db, repaired);
            },
            (line) => logs.push(line),
            fixedClock,
        );
    try {
        await run();
        expect(logs[0]).toBe(
            `[magic-context] legacy hidden-child cleanup cannot read ${broken.key}`,
        );
        expect(calls).toEqual(["01"]);
        expect(records(db)).toEqual([repaired]);
        await run();
        expect(calls).toEqual(["01", "repaired"]);
        expect(records(db)).toEqual([completion]);
    } finally {
        db.close();
    }
});

test("legacy cleanup does not mark over changed unreadable bytes", async () => {
    const db = fixture([unreadable(0)]);
    const changed = db.prepare(
        "SELECT hex(value) AS bytes FROM schema_migrations_meta WHERE key = ?",
    );
    try {
        db.exec("UPDATE schema_migrations_meta SET value = CAST(X'80' AS TEXT)");
        await cleanupLegacyHiddenChildren(
            db,
            async () => {},
            () => db.exec("UPDATE schema_migrations_meta SET value = CAST(X'81' AS TEXT)"),
            fixedClock,
        );
        expect(changed.get(`${prefix}00`)).toEqual({ bytes: "81" });
        expect(records(db)).toHaveLength(1);
        await cleanupLegacyHiddenChildren(
            db,
            async () => {},
            () => {},
            fixedClock,
        );
        expect(changed.get(`${prefix}00`)).toEqual({ bytes: "81" });
        expect(records(db)).toHaveLength(2);
    } finally {
        db.close();
    }
});

test("legacy cleanup removes the child on the first start after 25 empty records", async () => {
    const db = fixture([...Array.from({ length: 25 }, (_, index) => empty(index)), readable(25)]);
    const calls: string[] = [];
    try {
        await cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                calls.push(sessionID);
            },
            () => {},
            fixedClock,
        );
        // Master removes the child on its second start. The rows after cleanup are the same.
        expect(calls).toEqual(["25"]);
        expect(records(db)).toEqual([completion]);
    } finally {
        db.close();
    }
});

test("legacy cleanup calls first, last, first when the first removal fails once", async () => {
    const db = fixture([
        readable(0, "first"),
        ...Array.from({ length: 24 }, (_, index) => empty(index + 1)),
        readable(25, "last"),
    ]);
    const calls: string[] = [];
    const run = () =>
        cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                calls.push(sessionID);
                if (calls.length === 1) throw new Error("removal unavailable");
            },
            () => {},
            fixedClock,
        );
    try {
        await run();
        await run();
        // Master calls first, first, last. The last child waits until its second start.
        expect(calls).toEqual(["first", "last", "first"]);
        expect(records(db)).toEqual([completion]);
    } finally {
        db.close();
    }
});

test("legacy cleanup logs the first 25 unreadable records and summarizes the rest per start", async () => {
    const malformed = Array.from({ length: 28 }, (_, index) => unreadable(index));
    const db = fixture([...malformed, readable(28)]);
    try {
        for (let start = 0; start < 2; start++) {
            const logs: string[] = [];
            await cleanupLegacyHiddenChildren(
                db,
                async () => {
                    throw new Error("removal unavailable");
                },
                (line) => logs.push(line),
                fixedClock,
            );
            expect(logs).toEqual([
                ...malformed
                    .slice(0, 25)
                    .map(
                        ({ key }) =>
                            `[magic-context] legacy hidden-child cleanup cannot read ${key}`,
                    ),
                "[magic-context] legacy hidden child 28 cleanup deferred: Error: removal unavailable",
                "[magic-context] legacy hidden-child cleanup skipped 3 more unreadable records",
            ]);
            expect(records(db)).toEqual([...malformed, readable(28)]);
        }
    } finally {
        db.close();
    }
});

test("legacy cleanup fetches the 25th but not the 26th record with the first page", async () => {
    const malformed = Array.from({ length: 26 }, (_, index) => unreadable(index));
    const db = fixture(malformed);
    const calls: string[] = [];
    try {
        await cleanupLegacyHiddenChildren(
            db,
            async ({ sessionID }) => {
                calls.push(sessionID);
            },
            (line) => {
                if (!line.endsWith(`${prefix}00`)) return;
                put(db, readable(24));
                put(db, readable(25));
            },
            fixedClock,
        );
        expect(calls).toEqual(["25"]);
    } finally {
        db.close();
    }
});
