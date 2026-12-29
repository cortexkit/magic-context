import { afterEach, describe, expect, it } from "bun:test";
import { createHash } from "node:crypto";
import {
    existsSync,
    mkdirSync,
    readdirSync,
    readFileSync,
    renameSync,
    rmSync,
    unlinkSync,
    writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { LATEST_SUPPORTED_VERSION } from "@magic-context/core/features/magic-context/storage-db";
import { validateStoredCompartments } from "@magic-context/core/hooks/magic-context/compartment-runner-validation";
import { Database } from "@magic-context/core/shared/sqlite";
import { convertEntriesToRawMessages } from "@magic-context/pi-core/read-session-pi";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import { writeFileAtomic } from "../lib/atomic-write";
import {
    assertMigrationParentChain,
    formatMigrationOutcome,
    migrateOpenCodeSessionToPi,
    migrationKeyFor,
    type MigrationPendingRow,
    parseMigrateArgs,
    projectPathToPiDirSlug,
    runMigrateCli,
    sweepPendingMigrations,
} from "./migrate";

const tempDirs: string[] = [];
const databases: Array<{ close(): void }> = [];
const originalPiDir = process.env.PI_CODING_AGENT_DIR;

function tempDir(): string {
    const dir = createTestTempDirFromPath(join(tmpdir(), "mc-migrate-test-"));
    tempDirs.push(dir);
    return dir;
}

function makeDb() {
    const db = new Database(":memory:");
    databases.push(db);
    db.exec(`
        CREATE TABLE session (
            id text PRIMARY KEY,
            title text NOT NULL,
            directory text NOT NULL,
            path text,
            time_created integer NOT NULL
        );
        CREATE TABLE message (
            id text PRIMARY KEY,
            session_id text NOT NULL,
            time_created integer NOT NULL,
            data text NOT NULL
        );
        CREATE TABLE part (
            id text PRIMARY KEY,
            message_id text NOT NULL,
            session_id text NOT NULL,
            time_created integer NOT NULL,
            data text NOT NULL
        );
    `);
    return db;
}

function insertSyntheticSession(db: ReturnType<typeof makeDb>) {
    const sessionId = "ses_test";
    const cwd = "/tmp/migrate-project";
    db.prepare(
        "INSERT INTO session (id, title, directory, path, time_created) VALUES (?, ?, ?, ?, ?)",
    ).run(sessionId, "Test", cwd, null, 1000);

    const insertMessage = db.prepare(
        "INSERT INTO message (id, session_id, time_created, data) VALUES (?, ?, ?, ?)",
    );
    const insertPart = db.prepare(
        "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?, ?, ?, ?, ?)",
    );

    insertMessage.run(
        "msg_1",
        sessionId,
        1000,
        JSON.stringify({
            role: "user",
            model: { providerID: "anthropic", modelID: "claude-opus" },
        }),
    );
    insertPart.run(
        "prt_1",
        "msg_1",
        sessionId,
        1000,
        JSON.stringify({ type: "text", text: "hello" }),
    );
    insertPart.run("prt_2", "msg_1", sessionId, 1001, JSON.stringify({ type: "step-start" }));
    insertPart.run(
        "prt_3",
        "msg_1",
        sessionId,
        1002,
        JSON.stringify({ type: "file", filename: "image.png", url: "data:image/png;base64,abc" }),
    );
    insertPart.run("prt_4", "msg_1", sessionId, 1003, JSON.stringify({ type: "step-finish" }));

    insertMessage.run(
        "msg_2",
        sessionId,
        2000,
        JSON.stringify({ role: "assistant", providerID: "anthropic", modelID: "claude-opus" }),
    );
    insertPart.run(
        "prt_5",
        "msg_2",
        sessionId,
        2000,
        JSON.stringify({
            type: "reasoning",
            text: "thinking text",
            metadata: { anthropic: { signature: "signed-thinking" } },
        }),
    );
    insertPart.run(
        "prt_6",
        "msg_2",
        sessionId,
        2001,
        JSON.stringify({ type: "text", text: "assistant answer" }),
    );
    insertPart.run(
        "prt_7",
        "msg_2",
        sessionId,
        2002,
        JSON.stringify({
            type: "tool",
            tool: "bash",
            callID: "call_1",
            state: { input: { command: "echo hi" }, output: "hi\n" },
        }),
    );

    insertMessage.run("msg_3", sessionId, 3000, JSON.stringify({ role: "user" }));
    insertPart.run(
        "prt_8",
        "msg_3",
        sessionId,
        3000,
        JSON.stringify({ type: "text", text: "next" }),
    );

    return { sessionId, cwd };
}

function readJsonl(path: string) {
    return readFileSync(path, "utf-8")
        .trim()
        .split("\n")
        .map((line) => JSON.parse(line));
}

function makeCortexkitDb() {
    const ck = new Database(":memory:");
    databases.push(ck);
    ck.exec(`
        CREATE TABLE compartments (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          session_id TEXT NOT NULL,
          sequence INTEGER NOT NULL,
          start_message INTEGER NOT NULL,
          end_message INTEGER NOT NULL,
          start_message_id TEXT DEFAULT '',
          end_message_id TEXT DEFAULT '',
          title TEXT NOT NULL,
          content TEXT NOT NULL,
          p1 TEXT,
          p2 TEXT,
          p3 TEXT,
          p4 TEXT,
          importance INTEGER NOT NULL DEFAULT 50,
          episode_type TEXT,
          legacy INTEGER NOT NULL DEFAULT 0,
          created_at INTEGER NOT NULL,
          harness TEXT NOT NULL DEFAULT 'opencode',
          UNIQUE(session_id, sequence)
        );
        CREATE TABLE session_facts (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          session_id TEXT NOT NULL,
          category TEXT NOT NULL,
          content TEXT NOT NULL,
          created_at INTEGER NOT NULL,
          updated_at INTEGER NOT NULL,
          harness TEXT NOT NULL DEFAULT 'opencode'
        );
        CREATE TABLE authority_managed (
          project_path TEXT PRIMARY KEY,
          context_store_uuid TEXT NOT NULL,
          marked_at INTEGER NOT NULL
        );
        CREATE TABLE session_projects (
          session_id TEXT NOT NULL,
          harness TEXT NOT NULL,
          project_path TEXT NOT NULL,
          PRIMARY KEY (session_id, harness)
        );
        CREATE TABLE pending_session_cleanup (
          session_id TEXT PRIMARY KEY,
          harness TEXT NOT NULL,
          requested_at INTEGER NOT NULL,
          last_attempt_at INTEGER
        );
        CREATE TABLE migration_pending (
          migration_key TEXT PRIMARY KEY,
          source_session_id TEXT NOT NULL,
          target_harness TEXT NOT NULL,
          pi_session_id TEXT NOT NULL,
          final_path TEXT NOT NULL,
          stage_path TEXT NOT NULL,
          content_sha256 TEXT NOT NULL,
          phase TEXT NOT NULL CHECK (phase IN ('staged', 'db_committed')),
          created_at INTEGER NOT NULL
        );
    `);
    return ck;
}

type CortexkitTestDb = ReturnType<typeof makeCortexkitDb>;

function readJournalRows(ck: CortexkitTestDb): MigrationPendingRow[] {
    return ck.prepare("SELECT * FROM migration_pending ORDER BY created_at ASC").all() as never;
}

interface StoredRange {
    title: string;
    start_message: number;
    end_message: number;
    start_message_id: string;
    end_message_id: string;
}

/**
 * The migrated summaries' ranges, after checking them as the Pi runtime does
 * before each run of its historian: they begin at message 1 without a gap or
 * an overlap, and each id is the one the runtime reader gives that number.
 */
function rangesThatPiAccepts(
    ck: CortexkitTestDb,
    result: { piSessionId: string; outputPath: string },
): StoredRange[] {
    const rows = ck
        .prepare(
            "SELECT title, start_message, end_message, start_message_id, end_message_id FROM compartments WHERE session_id = ? ORDER BY sequence",
        )
        .all(result.piSessionId) as unknown as StoredRange[];
    expect(
        validateStoredCompartments(
            rows.map((row) => ({ startMessage: row.start_message, endMessage: row.end_message })),
        ),
    ).toBeNull();
    const messages = convertEntriesToRawMessages(readJsonl(result.outputPath));
    for (const row of rows) {
        expect(messages[row.start_message - 1]?.id).toBe(row.start_message_id);
        expect(messages[row.end_message - 1]?.id).toBe(row.end_message_id);
    }
    return rows;
}

afterEach(() => {
    if (originalPiDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
    else process.env.PI_CODING_AGENT_DIR = originalPiDir;
    for (const db of databases.splice(0)) db.close();
    for (const dir of tempDirs.splice(0)) {
        try {
            rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
        } catch {
            // Ignore EBUSY on Windows
        }
    }
});

describe("migrateOpenCodeSessionToPi", () => {
    it.each([
        [
            "duplicate entry ID",
            [
                { id: "a", parentId: null },
                { id: "a", parentId: null },
            ],
        ],
        ["missing parent", [{ id: "a", parentId: "absent" }]],
        [
            "parent chain loops",
            [
                { id: "a", parentId: "b" },
                { id: "b", parentId: "a" },
            ],
        ],
        [
            "does not reach every entry",
            [
                { id: "a", parentId: null },
                { id: "b", parentId: null },
            ],
        ],
    ] as const)("refuses to publish a branch with %s", (reason, branch) => {
        expect(() => assertMigrationParentChain([{ type: "session" }, ...branch])).toThrow(reason);
    });

    it.each([
        "pi",
        "omp",
    ] as const)("reserves source and generated entry IDs on one %s branch", (targetHarness) => {
        const db = makeDb();
        const cortexkitDb = makeCortexkitDb();
        const { sessionId } = insertSyntheticSession(db);
        db.exec("UPDATE part SET data = json_set(data, '$.callID', '00000000') WHERE id = 'prt_7'");
        cortexkitDb
            .prepare(`INSERT INTO compartments
            (session_id,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
            VALUES (?,0,1,1,'msg_1','msg_1','one','summary',5)`)
            .run(sessionId);

        // Every candidate collides once; the first also matches a source tool-call ID.
        let draws = 0;
        const options = {
            db,
            sessionId,
            cortexkitDb,
            targetHarness,
            piSessionsRoot: join(tempDir(), "sessions"),
            drawEntryId: () =>
                Math.floor(draws++ / 2)
                    .toString(16)
                    .padStart(8, "0"),
        };
        const result = migrateOpenCodeSessionToPi(options);
        const entries = readJsonl(result.outputPath).slice(1);
        expect(draws).toBe(2 * entries.length + 1);
        expect(entries.some((entry) => entry.type === "compaction")).toBe(true);
        expect(
            entries
                .flatMap((entry) => entry.message?.content ?? [])
                .find((part) => part.type === "toolCall")?.id,
        ).toBe("00000000");
        const ids = entries.map((entry) => entry.id);
        expect(ids).not.toContain("00000000");
        expect(new Set(ids).size).toBe(entries.length);
        expect(entries.map((entry) => entry.parentId)).toEqual([null, ...ids.slice(0, -1)]);
    });

    it("converts text, reasoning, tools, skips steps, and marks files", () => {
        const db = makeDb();
        const { sessionId, cwd } = insertSyntheticSession(db);
        const root = tempDir();

        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: null,
            sessionId,
            piSessionsRoot: root,
            now: new Date("2026-04-30T11:46:47.422Z"),
        });

        expect(projectPathToPiDirSlug("/Users/example/Work/OSS/opencode-magic-context")).toBe(
            "--Users-example-Work-OSS-opencode-magic-context--",
        );
        expect(result.outputPath).toContain(projectPathToPiDirSlug(cwd));
        expect(result.sourceMessageCount).toBe(3);
        const entries = readJsonl(result.outputPath);
        expect(entries[0]).toMatchObject({ type: "session", version: 3, cwd });
        expect(entries[1]).toMatchObject({
            type: "model_change",
            provider: "anthropic",
            modelId: "claude-opus",
        });
        expect(entries[2].message.content[0].text).toContain(
            "migrated from OpenCode session ses_test",
        );

        const messages = entries.slice(2).map((entry) => entry.message);
        expect(messages.map((message) => message.role)).toEqual([
            "user",
            "user",
            "user",
            "assistant",
            "assistant",
            "assistant",
            "toolResult",
            "user",
        ]);
        expect(
            messages.map((message) => message.content?.[0]?.text ?? message.content?.[0]?.thinking),
        ).toContain("<file omitted: image.png>");
        const thinking = messages.find((message) => message.content?.[0]?.type === "thinking");
        expect(thinking.content[0].thinking).toBe("thinking text");
        expect(thinking.content[0].thinkingSignature).toBeNull();
        expect(JSON.stringify(entries)).not.toContain("signed-thinking");

        const toolCall = messages.find((message) => message.content?.[0]?.type === "toolCall");
        expect(toolCall.content[0]).toEqual({
            type: "toolCall",
            id: "call_1",
            name: "bash",
            arguments: { command: "echo hi" },
        });
        const toolResult = messages.find((message) => message.role === "toolResult");
        expect(toolResult.toolCallId).toBe("call_1");
        expect(toolResult.content[0].text).toBe("hi\n");
        expect(toolResult.isError).toBe(false);
        expect(JSON.stringify(entries)).not.toContain("step-start");
        expect(JSON.stringify(entries)).not.toContain("step-finish");
    });

    it("keeps a failed tool's error text and marks its result as failed", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const insertTool = (id: string, state: object) =>
            db
                .prepare(
                    "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?, 'msg_2', ?, 2003, ?)",
                )
                .run(
                    `prt_${id}`,
                    sessionId,
                    JSON.stringify({ type: "tool", tool: "bash", callID: id, state }),
                );
        insertTool("failed", {
            status: "error",
            input: { command: "nope" },
            error: "nope: command not found",
        });
        insertTool("interrupted", {
            status: "error",
            input: { command: "make" },
            error: "Tool execution aborted",
            metadata: { interrupted: true, output: "compiling a.c" },
        });

        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: null,
            sessionId,
            piSessionsRoot: tempDir(),
        });
        const resultOf = (id: string) =>
            readJsonl(result.outputPath).find((entry) => entry.message?.toolCallId === id)?.message;
        expect(resultOf("failed")).toMatchObject({
            content: [{ type: "text", text: "nope: command not found" }],
            isError: true,
        });
        expect(resultOf("interrupted")).toMatchObject({
            content: [{ type: "text", text: "compiling a.c\n\nTool execution aborted" }],
            isError: true,
        });
    });

    it("chunks part lookups below conservative SQLite bind limits", () => {
        const db = makeDb();
        const sessionId = "ses_many_messages";
        db.prepare(
            "INSERT INTO session (id, title, directory, path, time_created) VALUES (?, ?, ?, ?, ?)",
        ).run(sessionId, "Large", "/tmp/large", null, 1);
        const insertMessage = db.prepare(
            "INSERT INTO message (id, session_id, time_created, data) VALUES (?, ?, ?, ?)",
        );
        const insertPart = db.prepare(
            "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?, ?, ?, ?, ?)",
        );
        db.transaction(() => {
            for (let index = 0; index < 1001; index++) {
                const messageId = `msg_${index.toString().padStart(4, "0")}`;
                insertMessage.run(messageId, sessionId, index, JSON.stringify({ role: "user" }));
                insertPart.run(
                    `part_${index.toString().padStart(4, "0")}`,
                    messageId,
                    sessionId,
                    index,
                    JSON.stringify({ type: "text", text: `message ${index}` }),
                );
            }
        })();
        const limitedDb = {
            prepare(sql: string) {
                const bindCount = (sql.match(/\?/g) ?? []).length;
                if (bindCount > 999) throw new Error("too many SQL variables");
                return db.prepare(sql);
            },
            exec: (sql: string) => db.exec(sql),
            close: () => db.close(),
        };

        const result = migrateOpenCodeSessionToPi({
            db: limitedDb as never,
            cortexkitDb: null,
            sessionId,
            piSessionsRoot: tempDir(),
            now: new Date("2026-04-30T11:46:47.422Z"),
            dryRun: true,
        });

        expect(result.sourceMessageCount).toBe(1001);
        expect(result.messageCount).toBe(1002);
    });

    it("limits to the most recent N source messages in chronological order", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: null,
            sessionId,
            piSessionsRoot: tempDir(),
            maxMessages: 2,
            now: new Date("2026-04-30T11:46:47.422Z"),
        });

        const entries = readJsonl(result.outputPath);
        const texts = entries
            .slice(2)
            .flatMap((entry) => entry.message.content ?? [])
            .map((content) => content.text ?? content.thinking)
            .filter(Boolean);
        expect(texts).not.toContain("hello");
        expect(texts).toContain("assistant answer");
        expect(texts.at(-1)).toBe("next");
    });

    it("dry-run reports bytes but writes nothing", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const root = tempDir();
        const writes: string[] = [];
        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: null,
            sessionId,
            piSessionsRoot: root,
            dryRun: true,
            now: new Date("2026-04-30T11:46:47.422Z"),
            fs: {
                writeFileAtomic: (path) => {
                    writes.push(path);
                },
                unlinkSync: () => {
                    throw new Error("unlink should not be called");
                },
            },
        });

        expect(result.dryRun).toBe(true);
        expect(result.byteCount).toBeGreaterThan(0);
        expect(writes).toEqual([]);
    });

    it("stages outside the sessions root, commits shared state, then renames into place", () => {
        const db = makeDb();
        const { sessionId, cwd } = insertSyntheticSession(db);
        const root = tempDir();
        const agentDir = join(root, "isolated", "agent");
        process.env.PI_CODING_AGENT_DIR = agentDir;
        const order: string[] = [];
        const cortexkitDb = makeCortexkitDb();
        const wrappedCortexkitDb = {
            prepare: cortexkitDb.prepare.bind(cortexkitDb),
            close: cortexkitDb.close.bind(cortexkitDb),
            exec: (sql: string) => {
                if (sql === "BEGIN IMMEDIATE") order.push("db-commit");
                return cortexkitDb.exec(sql);
            },
        };

        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: wrappedCortexkitDb,
            sessionId,
            now: new Date("2026-04-30T11:46:47.422Z"),
            fs: {
                writeFileAtomic: (path, data) => {
                    order.push("stage-write");
                    // The stage file lands OUTSIDE the sessions tree (no harness
                    // scanner suffix rules apply there).
                    expect(path.startsWith(join(agentDir, ".mc-migrations"))).toBe(true);
                    expect(path).not.toContain(join(agentDir, "sessions"));
                    expect(data.endsWith("\n")).toBe(true);
                    mkdirSync(dirname(path), { recursive: true });
                    writeFileSync(path, data, "utf-8");
                },
                unlinkSync: (path) => {
                    order.push("unlink");
                    unlinkSync(path);
                },
                existsSync: (path) => existsSync(path),
                renameSync: (from, to) => {
                    order.push("rename");
                    expect(from.startsWith(join(agentDir, ".mc-migrations"))).toBe(true);
                    expect(to.startsWith(join(agentDir, "sessions"))).toBe(true);
                    expect(to).toContain(projectPathToPiDirSlug(cwd));
                    renameSync(from, to);
                },
                mkdirSync: (path, options) => mkdirSync(path, options),
            },
        });

        expect(result.outputPath.startsWith(join(agentDir, "sessions"))).toBe(true);
        expect(order[0]).toBe("stage-write");
        expect(order[1]).toBe("db-commit");
        expect(order[2]).toBe("rename");
        expect(order).not.toContain("unlink");
        // Success clears the journal row.
        expect(readJournalRows(cortexkitDb)).toEqual([]);
    });

    it("refuses partial-message compartment conversion before staging or claiming a journal", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const cortexkitDb = makeCortexkitDb();
        cortexkitDb.exec("ALTER TABLE compartments ADD COLUMN end_block_index INTEGER");
        cortexkitDb
            .prepare(
                "INSERT INTO compartments(session_id, sequence, start_message, end_message, start_message_id, end_message_id, end_block_index, title, content, created_at, harness) VALUES (?, 0, 1, 2, 'm1', 'm2', 0, 'partial', 'body', 1, 'opencode')",
            )
            .run(sessionId);
        const writes: string[] = [];
        expect(() =>
            migrateOpenCodeSessionToPi({
                db,
                cortexkitDb,
                sessionId,
                piSessionsRoot: tempDir(),
                fs: {
                    writeFileAtomic: (path) => writes.push(path),
                    unlinkSync: () => {},
                    existsSync: (path) => existsSync(path),
                    renameSync: (from, to) => renameSync(from, to),
                    mkdirSync: (path, options) => mkdirSync(path, options),
                },
            }),
        ).toThrow("partial_message_compartments_require_recompaction");
        expect(writes).toEqual([]);
        expect(readJournalRows(cortexkitDb)).toEqual([]);
    });

    it("refuses module-managed source sessions before staging output", () => {
        const db = makeDb();
        const { sessionId, cwd } = insertSyntheticSession(db);
        const cortexkitDb = makeCortexkitDb();
        cortexkitDb
            .prepare(
                "INSERT INTO authority_managed (project_path, context_store_uuid, marked_at) VALUES (?, 'store-test', 0)",
            )
            .run("git:managed");
        cortexkitDb
            .prepare(
                "INSERT INTO session_projects (session_id, harness, project_path) VALUES (?, 'opencode', ?)",
            )
            .run(sessionId, "git:managed");
        const writes: string[] = [];

        expect(() =>
            migrateOpenCodeSessionToPi({
                db,
                cortexkitDb,
                sessionId,
                piSessionsRoot: tempDir(),
                fs: {
                    writeFileAtomic: (path) => writes.push(path),
                    unlinkSync: () => {},
                    existsSync: (path) => existsSync(path),
                    renameSync: (from, to) => renameSync(from, to),
                    mkdirSync: (path, options) => mkdirSync(path, options),
                },
            }),
        ).toThrow("(MC-C14)");
        expect(writes).toEqual([]);
        expect(readJournalRows(cortexkitDb)).toEqual([]);
    });

    it("skips a missing context DB without creating an empty file", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const root = tempDir();
        const contextDbPath = join(root, "missing", "context.db");

        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDbPath: contextDbPath,
            sessionId,
            piSessionsRoot: root,
            now: new Date("2026-04-30T11:46:47.422Z"),
        });

        expect(result.compartmentsCopied).toBe(0);
        expect(existsSync(contextDbPath)).toBe(false);
    });

    it("refuses a newer context DB before writing migration output", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const root = tempDir();
        const contextDbPath = join(root, "context.db");
        const contextDb = new Database(contextDbPath);
        // Derive from the live fence so a routine schema bump cannot stale this fixture.
        contextDb.exec(
            `CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY); INSERT INTO schema_migrations (version) VALUES (${LATEST_SUPPORTED_VERSION + 1})`,
        );
        contextDb.close();
        const writes: string[] = [];

        expect(() =>
            migrateOpenCodeSessionToPi({
                db,
                cortexkitDbPath: contextDbPath,
                sessionId,
                piSessionsRoot: root,
                fs: {
                    writeFileAtomic: (path) => writes.push(path),
                    unlinkSync: () => {},
                    existsSync: (path) => existsSync(path),
                    renameSync: (from, to) => renameSync(from, to),
                    mkdirSync: (path, options) => mkdirSync(path, options),
                },
            }),
        ).toThrow(
            `database schema v${LATEST_SUPPORTED_VERSION + 1} is newer than this CLI supports (max v${LATEST_SUPPORTED_VERSION})`,
        );
        expect(writes).toEqual([]);
    });
});

describe("migrateOpenCodeSessionToPi — token & magic-context bridging", () => {
    it("carries real assistant usage tokens through to the migrated assistant entries", () => {
        const db = makeDb();
        const sessionId = "ses_tok";
        db.prepare(
            "INSERT INTO session (id, title, directory, path, time_created) VALUES (?, ?, ?, ?, ?)",
        ).run(sessionId, "T", "/tmp/p", null, 1000);
        const insertMessage = db.prepare(
            "INSERT INTO message (id, session_id, time_created, data) VALUES (?, ?, ?, ?)",
        );
        const insertPart = db.prepare(
            "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?, ?, ?, ?, ?)",
        );
        insertMessage.run(
            "msg_a",
            sessionId,
            1000,
            JSON.stringify({
                role: "assistant",
                providerID: "openai",
                modelID: "gpt-5.5",
                tokens: {
                    input: 23573,
                    output: 171,
                    reasoning: 100,
                    total: 25380,
                    cache: { read: 1536, write: 0 },
                },
            }),
        );
        insertPart.run(
            "prt_a",
            "msg_a",
            sessionId,
            1000,
            JSON.stringify({ type: "text", text: "answer" }),
        );

        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: null,
            sessionId,
            piSessionsRoot: tempDir(),
            now: new Date("2026-04-30T11:46:47.422Z"),
        });

        const entries = readJsonl(result.outputPath);
        const assistantEntry = entries.find((e) => e.message?.role === "assistant");
        expect(assistantEntry?.message?.usage).toEqual({
            input: 23573,
            output: 171,
            cacheRead: 1536,
            cacheWrite: 0,
            totalTokens: 25380,
            cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
        });
        // Migration boundary marker is a user message — no `usage` field
        // per Pi convention (only assistant messages carry usage). The
        // synthetic-stub usage we computed for it is used internally by
        // makeMessageEntry but discarded for non-assistant roles.
        expect(entries[2].message.role).toBe("user");
        expect(entries[2].message.usage).toBeUndefined();
    });

    it("leaves hidden notices out and keeps every summary around them", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const insertNotice = (id: string, timeCreated: number, extraPart?: object) => {
            db.prepare(
                "INSERT INTO message (id, session_id, time_created, data) VALUES (?, ?, ?, ?)",
            ).run(id, sessionId, timeCreated, JSON.stringify({ role: "user" }));
            for (const [index, part] of [
                { type: "text", text: `HIDDEN-NOTICE ${id}`, ignored: true },
                ...(extraPart ? [extraPart] : []),
            ].entries()) {
                db.prepare(
                    "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?, ?, ?, ?, ?)",
                ).run(`prt_${id}_${index}`, id, sessionId, timeCreated, JSON.stringify(part));
            }
        };
        // At the start of the chat, between two summaries, and beside visible text.
        insertNotice("msg_0", 500);
        insertNotice("msg_2a", 2500);
        insertNotice("msg_4", 4000, { type: "text", text: "visible", ignored: false });

        const ck = makeCortexkitDb();
        const insertCompartment = ck.prepare(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, created_at, harness) VALUES (?, ?, ?, ?, ?, ?, ?, 'summary', 5, 'opencode')",
        );
        insertCompartment.run(sessionId, 0, 1, 3, "msg_0", "msg_2", "First");
        insertCompartment.run(sessionId, 1, 4, 5, "msg_2a", "msg_3", "Second");

        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: ck,
            sessionId,
            piSessionsRoot: join(tempDir(), "sessions"),
            now: new Date("2026-04-30T11:46:47.422Z"),
        });

        const entries = readJsonl(result.outputPath);
        expect(JSON.stringify(entries)).not.toContain("HIDDEN-NOTICE");
        const idOf = (text: string) =>
            entries.find((entry) => entry.message?.content?.[0]?.text === text)?.id;
        expect(idOf("visible")).toBeString();

        const rows = rangesThatPiAccepts(ck, result);
        expect(rows.map((row) => row.title)).toEqual(["First", "Second"]);
        expect(rows[1]?.start_message_id).toBe(idOf("next"));
    });

    it("keeps every summary of a chat whose newer message ids are the smaller ones", () => {
        const db = makeDb();
        const sessionId = "ses_wrap";
        db.prepare(
            "INSERT INTO session (id, title, directory, path, time_created) VALUES (?, 'T', '/tmp/p', NULL, 1)",
        ).run(sessionId);
        // The time in the ids started again at zero between "answer" and the notice.
        const messages: Array<[string, string, string, boolean]> = [
            ["msg_fffffffff000a", "user", "question", false],
            ["msg_fffffffff001a", "assistant", "answer", false],
            ["msg_fffffffff002a", "user", "NOTICE at an end", true],
            ["msg_000000001000a", "user", "NOTICE at a start", true],
            ["msg_000000002000a", "user", "more", false],
            ["msg_000000003000a", "assistant", "done", false],
            ["msg_000000004000a", "user", "NOTICE at the last end", true],
            ["msg_000000005000a", "user", "still open", false],
        ];
        for (const [index, [id, role, text, ignored]] of messages.entries()) {
            db.prepare(
                "INSERT INTO message (id, session_id, time_created, data) VALUES (?, ?, ?, ?)",
            ).run(id, sessionId, 1000 + index, JSON.stringify({ role }));
            db.prepare(
                "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?, ?, ?, ?, ?)",
            ).run(
                `prt_${id}`,
                id,
                sessionId,
                1000 + index,
                JSON.stringify({ type: "text", text, ignored }),
            );
        }
        const ck = makeCortexkitDb();
        const insertCompartment = ck.prepare(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, created_at, harness) VALUES (?, ?, ?, ?, ?, ?, ?, 'summary', 5, 'opencode')",
        );
        insertCompartment.run(sessionId, 0, 1, 3, messages[0]![0], messages[2]![0], "Before");
        insertCompartment.run(sessionId, 1, 4, 7, messages[3]![0], messages[6]![0], "After");

        const migrate = (maxMessages?: number) => {
            const result = migrateOpenCodeSessionToPi({
                db,
                cortexkitDb: ck,
                sessionId,
                maxMessages,
                piSessionsRoot: join(tempDir(), "sessions"),
            });
            const entries = readJsonl(result.outputPath);
            const textOf = (id: string) =>
                entries.find((entry) => entry.id === id)?.message?.content?.[0]?.text;
            return rangesThatPiAccepts(ck, result).map((row) => [
                row.title,
                textOf(row.end_message_id),
            ]);
        };
        expect(migrate()).toEqual([
            ["Before", "answer"],
            ["After", "done"],
        ]);
        // The first summary starts before the migrated messages, although its ids are
        // greater than theirs.
        expect(migrate(5)).toEqual([["After", "done"]]);
    });

    it("a summary whose last message was deleted ends at its start and hides nothing", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        ck.prepare(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, created_at, harness) VALUES (?, 0, 1, 2, 'msg_1', 'msg_9deleted', 'Kept', 'summary', 5, 'opencode')",
        ).run(sessionId);
        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: ck,
            sessionId,
            piSessionsRoot: join(tempDir(), "sessions"),
        });
        expect(result.compartmentsCopied).toBe(1);
        expect(result.boundariesApproximated).toBe(1);
        const entries = readJsonl(result.outputPath);
        const firstKept = entries.find((entry) => entry.type === "compaction")?.firstKeptEntryId;
        const kept = entries.find((entry) => entry.id === firstKept);
        expect(kept?.message?.content?.[0]?.thinking).toBe("thinking text");
    });

    it("stores the copied history under Oh My Pi's label, also over rows an older version left", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        const insertCompartment = ck.prepare(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, created_at, harness) VALUES (?, 0, 1, 3, 'msg_1', 'msg_2', ?, 'summary', 5, ?)",
        );
        const insertFact = ck.prepare(
            "INSERT INTO session_facts (session_id, category, content, created_at, updated_at, harness) VALUES (?, 'NAMING', ?, 1, 1, ?)",
        );
        insertCompartment.run(sessionId, "Source", "opencode");
        insertFact.run(sessionId, "Source", "opencode");
        // An interrupted run whose files were lost keeps its journal row, and the next
        // run uses the same chat id again.
        const root = tempDir();
        const key = migrationKeyFor(sessionId, "omp");
        insertCompartment.run("omp-session", "Older run", "pi");
        insertFact.run("omp-session", "Older run", "pi");
        ck.prepare(
            "INSERT INTO migration_pending VALUES (?, ?, 'omp', 'omp-session', ?, ?, '', 'db_committed', 1)",
        ).run(key, sessionId, join(root, "final.jsonl"), join(root, "stage.jsonl"));

        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: ck,
            sessionId,
            targetHarness: "omp",
            piSessionsRoot: join(root, "sessions"),
        });
        expect(result.piSessionId).toBe("omp-session");
        expect(
            ck
                .prepare(
                    `SELECT title AS text, harness FROM compartments WHERE session_id = 'omp-session'
                     UNION ALL
                     SELECT content, harness FROM session_facts WHERE session_id = 'omp-session'`,
                )
                .all(),
        ).toEqual([
            { text: "Source", harness: "omp" },
            { text: "Source", harness: "omp" },
        ]);
    });

    it("still drops a summary that starts before the migrated messages", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        ck.prepare(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, created_at, harness) VALUES (?, 0, 1, 3, 'msg_1', 'msg_3', 'Partly migrated', 'summary', 5, 'opencode')",
        ).run(sessionId);
        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: ck,
            sessionId,
            maxMessages: 1,
            piSessionsRoot: join(tempDir(), "sessions"),
        });
        expect(result.compartmentsCopied).toBe(0);
    });

    it("copies compartments and facts under harness='pi' with remapped Pi entry IDs", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);

        // Set up a minimal cortexkit DB with the schema the migrator
        // expects. We only care about compartments + session_facts here.
        const ck = makeCortexkitDb();
        // Two compartments under the source session.
        // Compartment 0: covers msg_1 → msg_2 (exact boundary match).
        ck.prepare(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, p1, p2, p3, p4, importance, episode_type, legacy, created_at, harness) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'opencode')",
        ).run(
            sessionId,
            0,
            1,
            2,
            "msg_1",
            "msg_2",
            "Comp 0",
            "summary 0",
            "p1 verbose",
            "p2 mid",
            "p3 terse",
            "p4 anchor",
            72,
            "design,bug",
            0,
            5,
        );
        // Compartment 1: its end message no longer exists, so it ends where it
        // starts. Stored as a legacy (v1) row to
        // confirm the legacy flag is preserved verbatim through migration.
        ck.prepare(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, importance, legacy, created_at, harness) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'opencode')",
        ).run(sessionId, 1, 3, 4, "msg_3", "msg_zzzz_unknown", "Comp 1", "summary 1", 50, 1, 6);

        ck.prepare(
            "INSERT INTO session_facts (session_id, category, content, created_at, updated_at, harness) VALUES (?, ?, ?, ?, ?, 'opencode')",
        ).run(sessionId, "ARCHITECTURE_DECISIONS", "Use SQLite", 7, 8);

        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: ck,
            sessionId,
            piSessionsRoot: join(tempDir(), "sessions"),
            now: new Date("2026-04-30T11:46:47.422Z"),
        });

        expect(result.compartmentsCopied).toBe(2);
        expect(result.factsCopied).toBe(1);
        expect(result.boundariesApproximated).toBe(1); // msg_zzzz_unknown replaced by the start

        // Read back the copied rows under the new Pi session id with
        // harness='pi'.
        type Row = {
            session_id: string;
            sequence: number;
            start_message_id: string;
            end_message_id: string;
            title: string;
            content: string;
            harness: string;
        };
        const piCompartments = ck
            .prepare(
                "SELECT session_id, sequence, start_message_id, end_message_id, title, content, p1, p2, p3, p4, importance, episode_type, legacy, harness FROM compartments WHERE session_id = ? AND harness = 'pi' ORDER BY sequence",
            )
            .all(result.piSessionId) as Array<
            Row & {
                p1: string | null;
                p2: string | null;
                p3: string | null;
                p4: string | null;
                importance: number;
                episode_type: string | null;
                legacy: number;
            }
        >;
        expect(piCompartments).toHaveLength(2);
        expect(piCompartments[0].title).toBe("Comp 0");
        expect(piCompartments[1].title).toBe("Comp 1");

        // v2 tier/metadata must survive migration (regression: bespoke INSERT
        // previously dropped p1-p4/importance/episode_type and forced legacy=0).
        expect(piCompartments[0].p1).toBe("p1 verbose");
        expect(piCompartments[0].p2).toBe("p2 mid");
        expect(piCompartments[0].p3).toBe("p3 terse");
        expect(piCompartments[0].p4).toBe("p4 anchor");
        expect(piCompartments[0].importance).toBe(72);
        expect(piCompartments[0].episode_type).toBe("design,bug");
        expect(piCompartments[0].legacy).toBe(0);
        // Legacy v1 row keeps legacy=1 and NULL tiers.
        expect(piCompartments[1].legacy).toBe(1);
        expect(piCompartments[1].p1).toBeNull();

        rangesThatPiAccepts(ck, result);

        // Facts copied with harness='pi'.
        type FactRow = {
            category: string;
            content: string;
            harness: string;
        };
        const piFacts = ck
            .prepare(
                "SELECT category, content, harness FROM session_facts WHERE session_id = ? AND harness = 'pi'",
            )
            .all(result.piSessionId) as FactRow[];
        expect(piFacts).toEqual([
            {
                category: "ARCHITECTURE_DECISIONS",
                content: "Use SQLite",
                harness: "pi",
            },
        ]);

        // Source rows remain untouched under harness='opencode'.
        const sourceCount = (
            ck
                .prepare(
                    "SELECT COUNT(*) as n FROM compartments WHERE session_id = ? AND harness = 'opencode'",
                )
                .get(sessionId) as { n: number }
        ).n;
        expect(sourceCount).toBe(2);
    });

    it("writes a Pi compaction marker at the last compartment boundary", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        ck.prepare(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, created_at, harness) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'opencode')",
        ).run(sessionId, 0, 1, 1, "msg_1", "msg_1", "Comp 0", "summary 0", 5);
        ck.prepare(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, created_at, harness) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'opencode')",
        ).run(sessionId, 1, 2, 2, "msg_2", "msg_2", "Comp 1", "summary 1", 6);

        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: ck,
            sessionId,
            piSessionsRoot: join(tempDir(), "sessions"),
            now: new Date("2026-04-30T11:46:47.422Z"),
        });

        expect(result.compactionMarkerWritten).toBe(true);
        const entries = readJsonl(result.outputPath);
        const compactions = entries.filter((entry) => entry.type === "compaction");
        expect(compactions).toHaveLength(1);
        const compaction = compactions[0];
        const compactionIndex = entries.indexOf(compaction);
        const parentIndex = entries.findIndex((entry) => entry.id === compaction.parentId);
        const firstKeptIndex = entries.findIndex(
            (entry) => entry.id === compaction.firstKeptEntryId,
        );

        expect(parentIndex).toBeGreaterThanOrEqual(0);
        expect(parentIndex).toBeLessThan(compactionIndex);
        expect(firstKeptIndex).toBeGreaterThan(compactionIndex);
        expect(compaction.fromHook).toBe(true);
        expect(compaction.tokensBefore).toBeGreaterThan(0);
        expect(entries[compactionIndex + 1].parentId).toBe(compaction.id);

        const seen = new Set<string>();
        for (const [index, entry] of entries.entries()) {
            if (entry.id) {
                if (index > 0 && entry.parentId !== null && entry.parentId !== undefined) {
                    expect(seen.has(entry.parentId)).toBe(true);
                }
                seen.add(entry.id);
            }
        }
    });

    it("skips compaction marker when no compartments are copied", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: makeCortexkitDb(),
            sessionId,
            piSessionsRoot: join(tempDir(), "sessions"),
            now: new Date("2026-04-30T11:46:47.422Z"),
        });

        expect(result.compartmentsCopied).toBe(0);
        expect(result.compactionMarkerWritten).toBe(false);
        expect(readJsonl(result.outputPath).filter((entry) => entry.type === "compaction")).toEqual(
            [],
        );
    });

    it("skips magic-context copy entirely when cortexkitDb is null", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: null,
            sessionId,
            piSessionsRoot: tempDir(),
            now: new Date("2026-04-30T11:46:47.422Z"),
        });
        expect(result.compartmentsCopied).toBe(0);
        expect(result.factsCopied).toBe(0);
    });

    it("dry run reports compartment/fact counts without inserting", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        ck.prepare(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, created_at, harness) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'opencode')",
        ).run(sessionId, 0, 1, 2, "msg_1", "msg_2", "Comp 0", "summary 0", 5);

        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: ck,
            sessionId,
            piSessionsRoot: tempDir(),
            dryRun: true,
            now: new Date("2026-04-30T11:46:47.422Z"),
            fs: {
                writeFileAtomic: () => {
                    throw new Error("writeFileAtomic should not be called");
                },
                unlinkSync: () => {
                    throw new Error("unlink should not be called");
                },
            },
        });
        expect(result.dryRun).toBe(true);
        expect(result.compartmentsCopied).toBe(1);

        // No Pi rows actually inserted on dry run.
        const piCount = (
            ck.prepare("SELECT COUNT(*) as n FROM compartments WHERE harness = 'pi'").get() as {
                n: number;
            }
        ).n;
        expect(piCount).toBe(0);
    });
});

describe("migration journal — crash-safe lifecycle", () => {
    function insertCompartment(ck: CortexkitTestDb, sessionId: string): void {
        ck.prepare(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, created_at, harness) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'opencode')",
        ).run(sessionId, 0, 1, 1, "msg_1", "msg_1", "Comp 0", "summary 0", 5);
    }

    function countPiCompartments(ck: CortexkitTestDb, piSessionId: string): number {
        return (
            ck
                .prepare(
                    "SELECT COUNT(*) AS n FROM compartments WHERE session_id = ? AND harness = 'pi'",
                )
                .get(piSessionId) as { n: number }
        ).n;
    }

    it("publishes nothing when an entry cannot be reached", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        insertCompartment(ck, sessionId);
        const sessionsRoot = join(tempDir(), "sessions");
        let draws = 0;
        expect(() =>
            migrateOpenCodeSessionToPi({
                db,
                sessionId,
                cortexkitDb: ck,
                piSessionsRoot: sessionsRoot,
                // The first entry gets no ID at all.
                drawEntryId: () => (draws++ === 0 ? "" : draws.toString(16).padStart(8, "0")),
            }),
        ).toThrow("invalid ID");
        const [row] = readJournalRows(ck);
        expect(existsSync(row.final_path)).toBe(false);
        expect(existsSync(row.stage_path)).toBe(false);
        expect(countPiCompartments(ck, row.pi_session_id)).toBe(0);
        expect(sweepPendingMigrations(ck).rolledBack).toBe(1);
    });

    it("commits nothing over a stage that another migration put in its place", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        insertCompartment(ck, sessionId);
        const sessionsRoot = join(tempDir(), "sessions");
        const disk = { writeFileAtomic, unlinkSync, existsSync, renameSync, mkdirSync };
        expect(() =>
            migrateOpenCodeSessionToPi({
                db,
                sessionId,
                cortexkitDb: ck,
                piSessionsRoot: sessionsRoot,
                fs: {
                    ...disk,
                    writeFileAtomic(path, data) {
                        writeFileAtomic(path, data);
                        ck.exec(
                            "UPDATE migration_pending SET stage_path = stage_path || '.other', content_sha256 = 'other'",
                        );
                    },
                },
            }),
        ).toThrow("changed in another process");
        const [row] = readJournalRows(ck);
        expect(row).toMatchObject({ phase: "staged", content_sha256: "other" });
        expect(countPiCompartments(ck, row.pi_session_id)).toBe(0);
        expect(existsSync(row.final_path)).toBe(false);
    });

    it("calls a rebuilt copy new, not lost", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        insertCompartment(ck, sessionId);
        const opts = {
            db,
            sessionId,
            cortexkitDb: ck,
            piSessionsRoot: join(tempDir(), "sessions"),
        };
        const disk = { writeFileAtomic, unlinkSync, existsSync, renameSync, mkdirSync };
        const interrupted = () =>
            migrateOpenCodeSessionToPi({
                ...opts,
                fs: {
                    ...disk,
                    renameSync() {
                        throw new Error("interrupted");
                    },
                },
            });
        expect(interrupted).toThrow("interrupted");
        const recovered = migrateOpenCodeSessionToPi(opts);
        const lines = formatMigrationOutcome(recovered, "Pi").join("\n");
        expect(lines).toContain(`Recovered Pi session JSONL: ${recovered.outputPath}`);
        expect(lines).not.toContain("Re-run");

        expect(interrupted).toThrow("interrupted");
        unlinkSync(readJournalRows(ck)[0].stage_path);
        const rebuilt = migrateOpenCodeSessionToPi(opts);
        const told = formatMigrationOutcome(rebuilt, "Pi").join("\n");
        expect(told).toContain("was lost before it was finished; a new copy was made");
        expect(told).toContain(rebuilt.outputPath);
        expect(told).not.toContain("LOST session migration content");
    });

    it.each([
        ["intact stage", "matches"],
        ["finished rename", "matches"],
        ["changed options", "differs"],
        ["edited source text", "differs"],
        ["edited source summary", "differs"],
        ["deleted source", "unverified"],
        ["legacy journal", "unverified"],
    ] as const)("reports the original copy without duplicating it after %s", (scenario, recovered) => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        insertCompartment(ck, sessionId);
        const sessionsRoot = join(tempDir(), "sessions");
        const opts = { db, sessionId, cortexkitDb: ck, piSessionsRoot: sessionsRoot };
        const disk = { writeFileAtomic, unlinkSync, existsSync, renameSync, mkdirSync };
        expect(() =>
            migrateOpenCodeSessionToPi({
                ...opts,
                fs: {
                    ...disk,
                    renameSync(from, to) {
                        if (scenario === "finished rename") renameSync(from, to);
                        throw new Error("interrupted before clearing the journal");
                    },
                },
            }),
        ).toThrow("interrupted before clearing the journal");
        const [row] = readJournalRows(ck);
        if (scenario === "edited source text") {
            db.exec("UPDATE part SET data = json_set(data, '$.text', 'edited') WHERE id = 'prt_1'");
        }
        if (scenario === "edited source summary")
            ck.exec("UPDATE compartments SET content = 'edited'");
        if (scenario === "deleted source") db.exec("DELETE FROM session");
        if (scenario === "legacy journal") {
            const legacyPath = join(dirname(row.stage_path), `${row.migration_key}.jsonl`);
            renameSync(row.stage_path, legacyPath);
            ck.prepare("UPDATE migration_pending SET stage_path = ?").run(legacyPath);
        }

        const result = migrateOpenCodeSessionToPi({
            ...opts,
            maxMessages: scenario === "changed options" ? 200 : undefined,
        });
        expect(result).toMatchObject({
            recovered,
            outputPath: row.final_path,
            piSessionId: row.pi_session_id,
        });
        expect(existsSync(row.final_path)).toBe(true);
        expect(readJournalRows(ck)).toEqual([]);
        expect(
            ck.prepare("SELECT count(*) AS n FROM compartments WHERE harness = 'pi'").get(),
        ).toEqual({ n: 1 });
    });

    it("happy path: stage lands outside the sessions root, final in it, journal row cleared", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        insertCompartment(ck, sessionId);
        const root = tempDir();
        const sessionsRoot = join(root, "sessions");

        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: ck,
            sessionId,
            piSessionsRoot: sessionsRoot,
            now: new Date("2026-04-30T11:46:47.422Z"),
        });

        expect(result.migrationKey).toBe(migrationKeyFor(sessionId, "pi"));
        expect(result.journalResumed).toBe(false);
        expect(result.recovery).toEqual({
            completed: 0,
            rolledForward: 0,
            rolledBack: 0,
            lost: [],
        });
        expect(existsSync(result.outputPath)).toBe(true);
        expect(result.outputPath.startsWith(sessionsRoot)).toBe(true);
        // The staged file was renamed away, not copied.
        expect(readdirSync(join(root, ".mc-migrations"))).toEqual([]);
        expect(readJournalRows(ck)).toEqual([]);
        expect(countPiCompartments(ck, result.piSessionId)).toBe(1);
    });

    it("a crash while staging leaves a phase=staged row and provably no shared state", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        insertCompartment(ck, sessionId);

        expect(() =>
            migrateOpenCodeSessionToPi({
                db,
                cortexkitDb: ck,
                sessionId,
                piSessionsRoot: join(tempDir(), "sessions"),
                now: new Date("2026-04-30T11:46:47.422Z"),
                fs: {
                    writeFileAtomic: () => {
                        throw new Error("disk full");
                    },
                    unlinkSync: () => {},
                    existsSync: () => false,
                    renameSync: () => {},
                    mkdirSync: () => {},
                },
            }),
        ).toThrow("disk full");

        const rows = readJournalRows(ck);
        expect(rows).toHaveLength(1);
        expect(rows[0].phase).toBe("staged");
        expect(rows[0].pi_session_id.length).toBeGreaterThan(0);
        expect(rows[0].content_sha256.length).toBe(64);
        // Ordering proof: the staged row committed BEFORE any shared state.
        expect(countPiCompartments(ck, rows[0].pi_session_id)).toBe(0);
    });

    it("aborts without shared state when a concurrent sweep rolled back its staged row", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        insertCompartment(ck, sessionId);
        const root = tempDir();
        const sessionsRoot = join(root, "sessions");
        const realFs = {
            writeFileAtomic,
            unlinkSync,
            existsSync,
            renameSync,
            mkdirSync,
        };

        // A plain `doctor` in another terminal sweeps the journal right after
        // this migration staged its file: the staged row and file are rolled back.
        expect(() =>
            migrateOpenCodeSessionToPi({
                db,
                cortexkitDb: ck,
                sessionId,
                piSessionsRoot: sessionsRoot,
                now: new Date("2026-04-30T11:46:47.422Z"),
                fs: {
                    ...realFs,
                    writeFileAtomic: (path: string, data: string) => {
                        writeFileAtomic(path, data);
                        expect(sweepPendingMigrations(ck, realFs).rolledBack).toBe(1);
                    },
                },
            }),
        ).toThrow(/journal/);

        expect(readJournalRows(ck)).toEqual([]);
        const piCompartments = ck
            .prepare("SELECT COUNT(*) AS n FROM compartments WHERE harness = 'pi'")
            .get() as { n: number };
        expect(piCompartments.n).toBe(0);
        expect(existsSync(sessionsRoot)).toBe(false);
    });

    it("replay after a post-commit crash reuses the journal identity and upserts shared state", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        insertCompartment(ck, sessionId);
        const sessionsRoot = join(tempDir(), "sessions");

        // Attempt 1 crashes AFTER the shared-state transaction committed but
        // before the stage file reached its final path (rename failure).
        expect(() =>
            migrateOpenCodeSessionToPi({
                db,
                cortexkitDb: ck,
                sessionId,
                piSessionsRoot: sessionsRoot,
                now: new Date("2026-04-30T11:46:47.422Z"),
                fs: {
                    writeFileAtomic: (path, data) => {
                        mkdirSync(dirname(path), { recursive: true });
                        writeFileSync(path, data, "utf-8");
                    },
                    unlinkSync: (path) => unlinkSync(path),
                    existsSync: (path) => existsSync(path),
                    renameSync: () => {
                        throw new Error("rename failed");
                    },
                    mkdirSync: (path, options) => mkdirSync(path, options),
                },
            }),
        ).toThrow("rename failed");

        const crashed = readJournalRows(ck);
        expect(crashed).toHaveLength(1);
        expect(crashed[0].phase).toBe("db_committed");
        const firstPiSessionId = crashed[0].pi_session_id;
        expect(countPiCompartments(ck, firstPiSessionId)).toBe(1);

        // The staged bytes are lost before the retry can roll forward.
        unlinkSync(crashed[0].stage_path);

        // Attempt 2 (real fs): the sweep reports the loss loudly, the journal
        // identity is reused, and the upsert-shaped shared-state commit cannot
        // UNIQUE-collide on the rows attempt 1 committed.
        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: ck,
            sessionId,
            piSessionsRoot: sessionsRoot,
            now: new Date("2026-04-30T12:00:00.000Z"),
        });

        expect(result.journalResumed).toBe(true);
        expect(result.piSessionId).toBe(firstPiSessionId);
        expect(result.recovery?.lost).toHaveLength(1);
        expect(result.recovery?.lost[0].migration_key).toBe(result.migrationKey);
        expect(result.recovery?.lost[0].content_sha256).toBe(crashed[0].content_sha256);
        // Exactly ONE set of shared rows — replaced, never duplicated.
        expect(countPiCompartments(ck, firstPiSessionId)).toBe(1);
        expect(readJournalRows(ck)).toEqual([]);
        expect(existsSync(result.outputPath)).toBe(true);
        expect(result.outputPath).toBe(crashed[0].final_path);
    });

    it.each([
        ["before replacement stage is written", false, false],
        ["after replacement stage is written", false, false],
        ["before replacement transaction commits", false, false],
        ["before replacement rename", true, false],
        ["after replacement rename", true, true],
    ] as const)("keeps file and summary IDs paired when interrupted %s", (step, committed, renamed) => {
        for (const observer of ["doctor", "migrate"]) {
            const db = makeDb();
            const { sessionId } = insertSyntheticSession(db);
            const ck = makeCortexkitDb();
            insertCompartment(ck, sessionId);
            const opts = {
                db,
                sessionId,
                cortexkitDb: ck,
                piSessionsRoot: join(tempDir(), "sessions"),
            };
            const disk = { writeFileAtomic, unlinkSync, existsSync, renameSync, mkdirSync };
            let originalId = 0;
            const fail = () => {
                throw new Error(step);
            };
            expect(() =>
                migrateOpenCodeSessionToPi({
                    ...opts,
                    drawEntryId: () => (originalId++).toString(16).padStart(8, "0"),
                    fs: { ...disk, renameSync: fail },
                }),
            ).toThrow(step);
            const [old] = readJournalRows(ck);
            const range = () =>
                ck
                    .prepare(
                        "SELECT start_message_id, end_message_id FROM compartments WHERE session_id = ?",
                    )
                    .get(old.pi_session_id);
            const oldRange = range();
            unlinkSync(old.stage_path);

            let replacementId = 0x100;
            const retry = {
                ...opts,
                drawEntryId: () => (replacementId++).toString(16).padStart(8, "0"),
            };
            let candidate: string | undefined;
            const interruptedDb = {
                prepare: ck.prepare.bind(ck),
                close: ck.close.bind(ck),
                exec(sql: string) {
                    if (sql === "COMMIT" && step === "before replacement transaction commits")
                        fail();
                    return ck.exec(sql);
                },
            };
            expect(() =>
                migrateOpenCodeSessionToPi({
                    ...retry,
                    cortexkitDb: interruptedDb,
                    fs: {
                        ...disk,
                        writeFileAtomic(path, data) {
                            candidate = path;
                            if (step === "before replacement stage is written") fail();
                            writeFileAtomic(path, data);
                            if (step === "after replacement stage is written") fail();
                        },
                        renameSync(from, to) {
                            if (step === "before replacement rename") fail();
                            renameSync(from, to);
                            if (step === "after replacement rename") fail();
                        },
                    },
                }),
            ).toThrow(step);

            const [pending] = readJournalRows(ck);
            expect(existsSync(old.final_path)).toBe(renamed);
            if (committed) {
                expect(pending).toMatchObject({ stage_path: candidate, phase: "db_committed" });
                const bytes = readFileSync(renamed ? pending.final_path : pending.stage_path);
                expect(pending.content_sha256).toBe(
                    createHash("sha256").update(bytes).digest("hex"),
                );
                expect(pending.content_sha256).not.toBe(old.content_sha256);
                expect(range()).not.toEqual(oldRange);
            } else {
                expect(pending).toEqual(old);
                expect(range()).toEqual(oldRange);
            }
            expect(candidate).not.toBe(old.stage_path);

            if (observer === "doctor") {
                const sweep = sweepPendingMigrations(ck);
                expect(sweep.lost).toEqual(committed ? [] : [old]);
                expect(sweep.completed + sweep.rolledForward).toBe(committed ? 1 : 0);
                if (!committed) {
                    expect(existsSync(old.final_path)).toBe(false);
                    expect(readJournalRows(ck)).toEqual([old]);
                    migrateOpenCodeSessionToPi(retry);
                }
            } else {
                const result = migrateOpenCodeSessionToPi(retry);
                expect(result.outputPath).toBe(old.final_path);
                expect(result.piSessionId).toBe(old.pi_session_id);
            }
            expect(
                rangesThatPiAccepts(ck, {
                    outputPath: old.final_path,
                    piSessionId: old.pi_session_id,
                }),
            ).toHaveLength(1);
            expect(readJournalRows(ck)).toEqual([]);
        }
    });

    it("the next run rolls back a staged-only crash and migrates with a fresh identity", () => {
        const db = makeDb();
        const { sessionId } = insertSyntheticSession(db);
        const ck = makeCortexkitDb();
        insertCompartment(ck, sessionId);
        const sessionsRoot = join(tempDir(), "sessions");

        expect(() =>
            migrateOpenCodeSessionToPi({
                db,
                cortexkitDb: ck,
                sessionId,
                piSessionsRoot: sessionsRoot,
                now: new Date("2026-04-30T11:46:47.422Z"),
                fs: {
                    writeFileAtomic: () => {
                        throw new Error("stage write failed");
                    },
                    unlinkSync: () => {},
                    existsSync: () => false,
                    renameSync: () => {},
                    mkdirSync: () => {},
                },
            }),
        ).toThrow("stage write failed");
        const crashed = readJournalRows(ck);
        expect(crashed).toHaveLength(1);
        expect(crashed[0].phase).toBe("staged");

        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: ck,
            sessionId,
            piSessionsRoot: sessionsRoot,
            now: new Date("2026-04-30T12:00:00.000Z"),
        });

        expect(result.recovery?.rolledBack).toBe(1);
        expect(result.journalResumed).toBe(false);
        expect(result.piSessionId).not.toBe(crashed[0].pi_session_id);
        expect(readJournalRows(ck)).toEqual([]);
        expect(existsSync(result.outputPath)).toBe(true);
        expect(countPiCompartments(ck, result.piSessionId)).toBe(1);
    });
});

describe("sweepPendingMigrations — phase reconciliation", () => {
    function seedRow(
        ck: CortexkitTestDb,
        dir: string,
        overrides: Partial<MigrationPendingRow> = {},
    ): MigrationPendingRow {
        const row: MigrationPendingRow = {
            migration_key: `key_${Math.random().toString(36).slice(2)}`,
            source_session_id: "ses_src",
            target_harness: "pi",
            pi_session_id: "pi_uuid",
            final_path: join(dir, "sessions", "--tmp--", "final.jsonl"),
            stage_path: join(dir, ".mc-migrations", "stage.jsonl"),
            content_sha256: "abc123",
            phase: "staged",
            created_at: 1,
            ...overrides,
        };
        ck.prepare(
            "INSERT INTO migration_pending (migration_key, source_session_id, target_harness, pi_session_id, final_path, stage_path, content_sha256, phase, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        ).run(
            row.migration_key,
            row.source_session_id,
            row.target_harness,
            row.pi_session_id,
            row.final_path,
            row.stage_path,
            row.content_sha256,
            row.phase,
            row.created_at,
        );
        return row;
    }

    it("staged + stage file ⇒ rolls back (stage removed, row deleted)", () => {
        const ck = makeCortexkitDb();
        const dir = tempDir();
        const row = seedRow(ck, dir);
        mkdirSync(dirname(row.stage_path), { recursive: true });
        writeFileSync(row.stage_path, "{}\n", "utf-8");

        const report = sweepPendingMigrations(ck);

        expect(report).toEqual({ completed: 0, rolledForward: 0, rolledBack: 1, lost: [] });
        expect(existsSync(row.stage_path)).toBe(false);
        expect(readJournalRows(ck)).toEqual([]);
    });

    it("staged without a stage file ⇒ row deleted anyway", () => {
        const ck = makeCortexkitDb();
        const row = seedRow(ck, tempDir());

        const report = sweepPendingMigrations(ck);

        expect(report.rolledBack).toBe(1);
        expect(readJournalRows(ck)).toEqual([]);
        expect(row.migration_key.length).toBeGreaterThan(0);
    });

    it("db_committed + stage file ⇒ rolls forward (rename completes, row deleted)", () => {
        const ck = makeCortexkitDb();
        const dir = tempDir();
        const row = seedRow(ck, dir, { phase: "db_committed" });
        mkdirSync(dirname(row.stage_path), { recursive: true });
        writeFileSync(row.stage_path, '{"type":"session"}\n', "utf-8");
        // The final path's parent directory never existed (the crash happened
        // before anything created it) — the sweep must still complete the rename.
        expect(existsSync(dirname(row.final_path))).toBe(false);

        const report = sweepPendingMigrations(ck);

        expect(report).toEqual({ completed: 0, rolledForward: 1, rolledBack: 0, lost: [] });
        expect(existsSync(row.final_path)).toBe(true);
        expect(existsSync(row.stage_path)).toBe(false);
        expect(readFileSync(row.final_path, "utf-8")).toBe('{"type":"session"}\n');
        expect(readJournalRows(ck)).toEqual([]);
    });

    it("final file present ⇒ row deleted regardless of phase (finished migration)", () => {
        const ck = makeCortexkitDb();
        const dir = tempDir();
        const row = seedRow(ck, dir, { phase: "db_committed" });
        mkdirSync(dirname(row.final_path), { recursive: true });
        writeFileSync(row.final_path, "{}\n", "utf-8");

        const report = sweepPendingMigrations(ck);

        expect(report.completed).toBe(1);
        expect(report.lost).toEqual([]);
        expect(readJournalRows(ck)).toEqual([]);
    });

    it("db_committed without any file ⇒ reported lost and the row is kept", () => {
        const ck = makeCortexkitDb();
        const row = seedRow(ck, tempDir(), {
            phase: "db_committed",
            content_sha256: "deadbeef",
        });

        const report = sweepPendingMigrations(ck);

        expect(report).toEqual({ completed: 0, rolledForward: 0, rolledBack: 0, lost: [row] });
        // Never silently deleted: the checksum row survives to name the loss.
        expect(readJournalRows(ck)).toEqual([row]);
    });

    it("leaves a pending Rust cleanup marker and project coordinate untouched", () => {
        const ck = makeCortexkitDb();
        const dir = tempDir();
        const row = seedRow(ck, dir);
        mkdirSync(dirname(row.stage_path), { recursive: true });
        writeFileSync(row.stage_path, "{}\n", "utf-8");
        ck.prepare(
            "INSERT INTO session_projects (session_id, harness, project_path) VALUES (?, 'opencode', 'git:migration-cleanup')",
        ).run(row.source_session_id);
        ck.prepare(
            "INSERT INTO pending_session_cleanup (session_id, harness, requested_at) VALUES (?, 'opencode:rust', 1)",
        ).run(row.source_session_id);

        expect(sweepPendingMigrations(ck).rolledBack).toBe(1);
        expect(
            ck
                .prepare("SELECT harness FROM pending_session_cleanup WHERE session_id = ?")
                .get(row.source_session_id),
        ).toEqual({ harness: "opencode:rust" });
        expect(
            ck
                .prepare("SELECT project_path FROM session_projects WHERE session_id = ?")
                .get(row.source_session_id),
        ).toEqual({ project_path: "git:migration-cleanup" });
    });

    it("is a no-op when the journal table does not exist", () => {
        const db = new Database(":memory:");
        databases.push(db);
        const report = sweepPendingMigrations(db);
        expect(report).toEqual({ completed: 0, rolledForward: 0, rolledBack: 0, lost: [] });
    });
});

describe("the ranges of migrated summaries", () => {
    type SourcePart = Record<string, unknown>;
    const text = (value: string, extra: SourcePart = {}): SourcePart => ({
        type: "text",
        text: value,
        ...extra,
    });
    const tool = (callID: string): SourcePart => ({
        type: "tool",
        tool: "bash",
        callID,
        state: { input: { command: "ls" }, output: "ok" },
    });

    /** Migrate a chat of `messages` with one summary for each `[from, to]` pair of ids. */
    function migrateWith(
        messages: Array<[id: string, role: "user" | "assistant", ...parts: SourcePart[]]>,
        summaries: Array<[from: string, to: string]>,
        targetHarness?: "omp",
    ) {
        const db = makeDb();
        db.prepare(
            "INSERT INTO session (id, title, directory, path, time_created) VALUES ('ses_r', 'Ranges', '/tmp/r', NULL, 1)",
        ).run();
        for (const [index, [id, role, ...parts]] of messages.entries()) {
            const time = 1000 * (index + 1);
            db.prepare(
                "INSERT INTO message (id, session_id, time_created, data) VALUES (?, 'ses_r', ?, ?)",
            ).run(id, time, JSON.stringify({ role }));
            for (const [part, data] of parts.entries()) {
                db.prepare(
                    "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?, ?, 'ses_r', ?, ?)",
                ).run(`prt_${id}_${part}`, id, time + part, JSON.stringify(data));
            }
        }
        const ck = makeCortexkitDb();
        const position = (id: string) => messages.findIndex((message) => message[0] === id) + 1;
        for (const [sequence, [from, to]] of summaries.entries()) {
            ck.prepare(
                "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, created_at, harness) VALUES ('ses_r', ?, ?, ?, ?, ?, ?, 'summary', 5, 'opencode')",
            ).run(sequence, position(from), position(to), from, to, `${from} to ${to}`);
        }
        const result = migrateOpenCodeSessionToPi({
            db,
            cortexkitDb: ck,
            sessionId: "ses_r",
            targetHarness,
            piSessionsRoot: join(tempDir(), "sessions"),
        });
        const entries = readJsonl(result.outputPath);
        const find = (matches: (message: Record<string, any>) => boolean): string =>
            entries.find((entry) => entry.message && matches(entry.message))?.id;
        return {
            result,
            entries,
            rows: rangesThatPiAccepts(ck, result),
            idOf: (value: string) => find((message) => message.content?.[0]?.text === value),
            callId: () => find((message) => message.content?.[0]?.type === "toolCall"),
            resultId: () => find((message) => message.role === "toolResult"),
            firstKept: () => entries.find((entry) => entry.type === "compaction")?.firstKeptEntryId,
        };
    }

    it("begin at the first message and follow each other, also around uncovered messages", () => {
        const chat = migrateWith(
            [
                ["a", "user", text("one")],
                ["b", "assistant", text("two")],
                ["c", "user", text("three")],
                ["d", "assistant", text("four")],
                ["e", "user", text("five")],
            ],
            [
                ["b", "b"],
                ["d", "d"],
            ],
        );
        expect(chat.rows.map((row) => row.end_message_id)).toEqual([
            chat.idOf("two"),
            chat.idOf("four"),
        ]);
        expect(chat.firstKept()).toBe(chat.idOf("five"));
    });

    it("end at the call when its result shares a message with the next prompt", () => {
        for (const target of [undefined, "omp" as const]) {
            const chat = migrateWith(
                [
                    ["a", "user", text("one")],
                    ["b", "assistant", text("two"), tool("call_1")],
                    ["c", "user", text("not summarized yet")],
                ],
                [["a", "b"]],
                target,
            );
            expect(chat.callId()).toBeString();
            expect(chat.rows[0]?.end_message_id).toBe(chat.callId());
            // The next run of the historian begins with the prompt.
            const messages = convertEntriesToRawMessages(chat.entries);
            expect(messages[chat.rows[0]!.end_message]?.id).toBe(chat.idOf("not summarized yet"));
            expect(chat.firstKept()).toBe(chat.idOf("not summarized yet"));
        }
    });

    it("end with the result inside a turn and at the end of a chat", () => {
        const inside = migrateWith(
            [
                ["a", "user", text("one")],
                ["b", "assistant", tool("call_1")],
                ["c", "assistant", text("three")],
            ],
            [["a", "b"]],
        );
        const atTheEnd = migrateWith(
            [
                ["a", "user", text("one")],
                ["b", "assistant", tool("call_1")],
            ],
            [["a", "b"]],
        );
        for (const chat of [inside, atTheEnd])
            expect(chat.rows[0]?.end_message_id).toBe(`synth-user-${chat.resultId()}`);
        expect(inside.firstKept()).toBe(inside.idOf("three"));
    });

    it("end at a prompt that the summary covers", () => {
        const chat = migrateWith(
            [
                ["a", "user", text("one")],
                ["b", "assistant", tool("call_1")],
                ["c", "user", text("three")],
                ["d", "assistant", text("four")],
            ],
            [["b", "c"]],
        );
        expect(chat.rows[0]?.end_message_id).toBe(chat.idOf("three"));
    });

    it("leave a summary out that covered hidden notices alone", () => {
        const chat = migrateWith(
            [
                ["a", "user", text("one")],
                ["b", "assistant", text("two")],
                ["c", "user", text("notice", { ignored: true })],
                ["d", "user", text("four")],
                ["e", "assistant", text("five")],
            ],
            [
                ["a", "b"],
                ["c", "c"],
                ["d", "e"],
            ],
        );
        expect(chat.rows.map((row) => row.title)).toEqual(["a to b", "d to e"]);
        expect(chat.result.compartmentsCopied).toBe(2);
    });

    it("don't depend on the compaction marker among the entries", () => {
        const chat = migrateWith(
            [
                ["a", "user", text("one")],
                ["b", "assistant", text("two")],
                ["c", "user", text("three")],
            ],
            [["a", "b"]],
        );
        expect(chat.result.compactionMarkerWritten).toBe(true);
        const withoutMarker = chat.entries.filter((entry) => entry.type !== "compaction");
        expect(convertEntriesToRawMessages(withoutMarker).map((message) => message.id)).toEqual(
            convertEntriesToRawMessages(chat.entries).map((message) => message.id),
        );
    });
});

describe("migrate CLI parsing", () => {
    it("parses required flags", () => {
        expect(
            parseMigrateArgs([
                "--from",
                "opencode",
                "--to",
                "pi",
                "--session",
                "ses_x",
                "--max-messages",
                "5",
                "--dry-run",
            ]),
        ).toEqual({ from: "opencode", to: "pi", session: "ses_x", maxMessages: 5, dryRun: true });
    });

    it("accepts OMP as a Pi-compatible migration target", () => {
        expect(
            parseMigrateArgs(["--from", "opencode", "--to", "omp", "--session", "ses_x"]),
        ).toEqual({ from: "opencode", to: "omp", session: "ses_x" });
    });

    it("rejects unsupported migration directions clearly", async () => {
        const originalError = console.error;
        const errors: string[] = [];
        console.error = (message?: unknown) => {
            errors.push(String(message));
        };
        try {
            const code = await runMigrateCli([
                "--from",
                "pi",
                "--to",
                "opencode",
                "--session",
                "ses_x",
            ]);
            expect(code).toBe(1);
            expect(errors.join("\n")).toContain("pi → opencode is not yet supported");
        } finally {
            console.error = originalError;
        }
    });
});
