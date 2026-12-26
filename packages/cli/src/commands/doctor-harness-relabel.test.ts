import { describe, expect, it } from "bun:test";
import { OPENCODE2_RELABEL_STATE_KEY } from "@magic-context/core/features/magic-context/opencode2-relabel";
import {
    initializeDatabase,
    runMigrations,
} from "@magic-context/core/features/magic-context/storage";
import { Database } from "@magic-context/core/shared/sqlite";
import {
    repairMigratedOmpHistoryLabels,
    reportUnresolvedHarnessRelabel,
} from "./doctor-harness-relabel";

function contextDatabase(): Database {
    const db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    return db;
}

function recordUnresolved(db: Database, sessionIds: string[]): void {
    db.prepare(
        `INSERT INTO schema_migrations_meta (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value`,
    ).run(
        OPENCODE2_RELABEL_STATE_KEY,
        JSON.stringify({
            reason: "store_not_found",
            lookedFor: "/home/example/.local/share/opencode/opencode.db",
            sessionIds,
            recordedAt: 1_700_000_000_000,
        }),
    );
}

describe("doctor: unverified OpenCode harness labels", () => {
    it("stays silent when the repair had a store to read", () => {
        const db = contextDatabase();
        try {
            const warnings: string[] = [];
            expect(
                reportUnresolvedHarnessRelabel({
                    db,
                    warn: (message) => warnings.push(message),
                    detail: (message) => warnings.push(message),
                }),
            ).toBe(false);
            expect(warnings).toEqual([]);
        } finally {
            db.close();
        }
    });

    it("names the affected sessions and where the store was looked for", () => {
        const db = contextDatabase();
        try {
            recordUnresolved(db, ["ses-a", "ses-b"]);
            const warnings: string[] = [];
            const details: string[] = [];
            expect(
                reportUnresolvedHarnessRelabel({
                    db,
                    warn: (message) => warnings.push(message),
                    detail: (message) => details.push(message),
                }),
            ).toBe(true);
            expect(warnings).toHaveLength(1);
            expect(warnings[0]).toContain("2 session(s)");
            expect(warnings[0]).toContain("store_not_found");
            expect(warnings[0]).toContain("/home/example/.local/share/opencode/opencode.db");
            expect(warnings[0]).toContain("OPENCODE_DB");
            expect(details).toEqual(["  ses-a", "  ses-b"]);
        } finally {
            db.close();
        }
    });

    it("caps a long session list and says how many were left out", () => {
        const db = contextDatabase();
        try {
            recordUnresolved(
                db,
                Array.from({ length: 25 }, (_, index) => `ses-${index}`),
            );
            const details: string[] = [];
            reportUnresolvedHarnessRelabel({
                db,
                warn: () => undefined,
                detail: (message) => details.push(message),
            });
            expect(details).toHaveLength(21);
            expect(details.at(-1)).toBe("  …and 5 more");
        } finally {
            db.close();
        }
    });
});

describe("doctor: history labels of chats migrated to Oh My Pi", () => {
    const PROJECT = "git:project";

    function migratedStore(): Database {
        const db = contextDatabase();
        const bind = db.prepare(
            "INSERT INTO session_projects (session_id, harness, project_path, updated_at) VALUES (?, ?, ?, 1)",
        );
        bind.run("migrated", "omp", PROJECT);
        bind.run("facts-only", "omp", PROJECT);
        bind.run("both-hosts", "omp", PROJECT);
        bind.run("both-hosts", "pi", PROJECT);
        bind.run("pi-only", "pi", PROJECT);
        for (const id of ["migrated", "both-hosts", "pi-only"]) {
            db.prepare(
                "INSERT INTO compartments (session_id, sequence, start_message, end_message, title, content, created_at, harness) VALUES (?, 0, 1, 2, 'T', 'summary', 1, 'pi')",
            ).run(id);
        }
        for (const id of ["migrated", "facts-only", "pi-only"]) {
            db.prepare(
                "INSERT INTO session_facts (session_id, category, content, created_at, updated_at, harness) VALUES (?, 'NAMING', 'fact', 1, 1, 'pi')",
            ).run(id);
        }
        return db;
    }

    function labels(db: Database): string[] {
        return (
            db
                .prepare(
                    `SELECT 'summary ' || session_id || ' ' || harness AS label FROM compartments
                     UNION ALL SELECT 'fact ' || session_id || ' ' || harness FROM session_facts
                     ORDER BY 1`,
                )
                .all() as Array<{ label: string }>
        ).map((row) => row.label);
    }

    function run(db: Database, fix: boolean) {
        const messages: string[] = [];
        const count = repairMigratedOmpHistoryLabels({
            db,
            fix,
            warn: (message) => messages.push(`warn ${message}`),
            info: (message) => messages.push(`info ${message}`),
        });
        return { count, messages };
    }

    const LEFT_ALONE = "info 1 chat(s) that both Oh My Pi and Pi have opened are not repaired";

    it("only reports the chats without --fix", () => {
        const db = migratedStore();
        try {
            const before = labels(db);
            const { count, messages } = run(db, false);
            expect(count).toBe(2);
            expect(messages).toHaveLength(2);
            expect(messages[0]).toStartWith(LEFT_ALONE);
            expect(messages[1]).toStartWith("warn 2 chat(s)");
            expect(messages[1]).toContain("doctor --fix");
            expect(labels(db)).toEqual(before);
        } finally {
            db.close();
        }
    });

    it("relabels chats only Oh My Pi has opened, so they are picked for embedding, once", () => {
        const db = migratedStore();
        try {
            // The condition every embedding query puts on the two labels.
            const embeddable = () =>
                db
                    .prepare(
                        `SELECT c.session_id AS id FROM compartments c
                         JOIN session_projects sp
                           ON sp.session_id = c.session_id AND sp.harness = c.harness
                         WHERE sp.harness = 'omp'`,
                    )
                    .all();
            expect(embeddable()).toEqual([]);
            expect(run(db, true).count).toBe(2);
            expect(embeddable()).toEqual([{ id: "migrated" }]);
            expect(labels(db)).toEqual([
                "fact facts-only omp",
                "fact migrated omp",
                "fact pi-only pi",
                "summary both-hosts pi",
                "summary migrated omp",
                "summary pi-only pi",
            ]);
            // Every other chat is repaired. The one that Pi has opened too is left as it
            // is, so doctor mentions it again.
            const again = run(db, true);
            expect(again.count).toBe(0);
            expect(again.messages).toHaveLength(1);
            expect(again.messages[0]).toStartWith(LEFT_ALONE);
        } finally {
            db.close();
        }
    });

    it("says nothing about left out chats when there are none", () => {
        const db = migratedStore();
        try {
            db.exec("DELETE FROM session_projects WHERE session_id = 'both-hosts'");
            expect(run(db, true).messages).toHaveLength(1);
            expect(run(db, true)).toEqual({ count: 0, messages: [] });
        } finally {
            db.close();
        }
    });
});
