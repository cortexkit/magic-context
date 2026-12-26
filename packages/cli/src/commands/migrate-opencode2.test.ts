import { afterEach, describe, expect, it } from "bun:test";
import { spawnSync } from "node:child_process";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Database } from "@magic-context/core/shared/sqlite";
import { convertEntriesToRawMessages } from "@magic-context/pi-core/read-session-pi";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import { type MigrateOpenCodeSessionToPiOptions, migrateOpenCodeSessionToPi } from "./migrate";

const tempDirs: string[] = [];
const databases: Database[] = [];

afterEach(() => {
    for (const db of databases.splice(0)) db.close();
    for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function tempDir(): string {
    const dir = createTestTempDirFromPath(join(tmpdir(), "mc-migrate-oc2-"));
    tempDirs.push(dir);
    return dir;
}

const OLD_TABLES = `
    CREATE TABLE session (
        id TEXT PRIMARY KEY, title TEXT, directory TEXT, path TEXT, revert TEXT,
        time_created INTEGER, time_updated INTEGER
    );
    CREATE TABLE message (
        id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT
    );
    CREATE TABLE part (
        id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT
    );`;

const NEW_TABLES = `
    CREATE TABLE session_v2 (
        id TEXT PRIMARY KEY, title TEXT, directory TEXT, path TEXT, revert TEXT,
        fork_session_id TEXT, fork_boundary TEXT, time_created INTEGER, time_updated INTEGER
    );
    CREATE TABLE session_message (
        id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER,
        time_created INTEGER, time_updated INTEGER, data TEXT
    );`;

const CHAT = "ses_chat";
const MODEL = { providerID: "anthropic", modelID: "claude-old" };

/** An OpenCode store on disk: OpenCode 2 reads it through a connection of its own. */
class Store {
    readonly path = join(tempDir(), "opencode.db");
    readonly db = new Database(this.path);
    private readonly nextSeq = new Map<string, number>();

    constructor(tables = OLD_TABLES + NEW_TABLES) {
        databases.push(this.db);
        this.db.exec(tables);
    }

    session(table: "session" | "session_v2", id: string, columns: Record<string, unknown> = {}) {
        const row = { id, title: "T", directory: "/tmp/p", time_created: 1, time_updated: 1 };
        this.insert(table, { ...row, ...columns });
    }

    /** A message in OpenCode 1's tables. A part given as a string is a text part. */
    old(id: string, time: number, data: object, ...parts: Array<string | object>) {
        const row = { id, session_id: CHAT, time_created: time, time_updated: time };
        this.insert("message", { ...row, data: JSON.stringify(data) });
        for (const [index, part] of parts.entries()) {
            const value = typeof part === "string" ? { type: "text", text: part } : part;
            this.insert("part", {
                id: `prt_${id}_${index}`,
                message_id: id,
                session_id: CHAT,
                time_created: time,
                data: JSON.stringify(value),
            });
        }
    }

    /** The next row of a chat in OpenCode 2. */
    row(id: string, time: number, type: string, data: object, session = CHAT) {
        const seq = this.nextSeq.get(session) ?? 0;
        this.nextSeq.set(session, seq + 1);
        this.insert("session_message", {
            id,
            session_id: session,
            type,
            seq,
            time_created: time,
            time_updated: time,
            data: JSON.stringify({ time: { created: time }, ...data }),
        });
    }

    answer(id: string, time: number, text: string, model = "claude-new", session = CHAT) {
        this.row(
            id,
            time,
            "assistant",
            {
                model: { providerID: "openai", id: model },
                content: [{ type: "text", text }],
                tokens: { input: 7, output: 3, reasoning: 0, cache: { read: 5, write: 0 } },
            },
            session,
        );
    }

    private insert(table: string, row: Record<string, unknown>) {
        const names = Object.keys(row);
        this.db
            .prepare(
                `INSERT INTO ${table} (${names.join(", ")}) VALUES (${names.map(() => "?").join(", ")})`,
            )
            .run(...(Object.values(row) as string[]));
    }
}

/** Stands for the note that starts every migrated chat. The first summary takes it in. */
const OPENING_NOTE = "(opening note)";
const MARK_SUMMARY = "[Compacted by magic-context — session history is managed by the plugin]";

/**
 * A chat that began in OpenCode 1 and was converted. Magic Context had marked the
 * person's second message, so the conversion made a compaction of it.
 */
function convertedStore(): Store {
    const store = new Store();
    store.session("session", CHAT);
    store.old("msg_1", 10, { role: "user", model: MODEL }, "first question");
    store.old("msg_2", 20, { role: "assistant", ...MODEL }, "first answer");
    store.old("msg_3", 30, { role: "user", model: MODEL }, "second question", {
        type: "compaction",
        auto: true,
    });
    store.old("msg_4", 40, { role: "assistant", ...MODEL }, "second answer");

    store.session("session_v2", CHAT, { time_updated: 60 });
    store.row("msg_1", 10, "user", { text: "first question" });
    store.answer("msg_2", 20, "first answer");
    store.row("msg_3", 30, "compaction", { status: "completed", summary: MARK_SUMMARY });
    store.answer("msg_4", 40, "second answer");
    return store;
}

/** Magic Context's database with the tables that a migration touches. */
function contextStore(): Database {
    const db = new Database(":memory:");
    databases.push(db);
    db.exec(`
        CREATE TABLE compartments (
            id INTEGER PRIMARY KEY, session_id TEXT, sequence INTEGER,
            start_message INTEGER, end_message INTEGER, start_message_id TEXT, end_message_id TEXT,
            title TEXT, content TEXT, p1 TEXT, p2 TEXT, p3 TEXT, p4 TEXT,
            importance INTEGER, episode_type TEXT, legacy INTEGER, created_at INTEGER,
            harness TEXT, UNIQUE(session_id, sequence)
        );
        CREATE TABLE session_facts (
            id INTEGER PRIMARY KEY, session_id TEXT, category TEXT, content TEXT,
            created_at INTEGER, updated_at INTEGER, harness TEXT
        );
        CREATE TABLE migration_pending (
            migration_key TEXT PRIMARY KEY, source_session_id TEXT, target_harness TEXT,
            pi_session_id TEXT, final_path TEXT, stage_path TEXT, content_sha256 TEXT,
            phase TEXT, created_at INTEGER
        );`);
    return db;
}

let sequence = 0;
function addSummary(
    db: Database,
    title: string,
    [start, end]: [string, string],
    { harness = "opencode", createdAt = 1, session = CHAT } = {},
) {
    db.prepare(
        `INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id,
             end_message_id, title, content, legacy, created_at, harness)
         VALUES (?, ?, 1, 1, ?, ?, ?, 'summary', 0, ?, ?)`,
    ).run(session, sequence++, start, end, title, createdAt, harness);
}

function addFact(db: Database, content: string, { harness = "opencode", createdAt = 1 } = {}) {
    db.prepare(
        `INSERT INTO session_facts (session_id, category, content, created_at, updated_at, harness)
         VALUES (?, 'NAMING', ?, ?, ?, ?)`,
    ).run(CHAT, content, createdAt, createdAt, harness);
}

interface PiEntry {
    type: string;
    id: string;
    message?: {
        role: string;
        content: Array<{ type: string; text?: string; thinking?: string; name?: string }>;
        [key: string]: unknown;
    };
    [key: string]: unknown;
}

function migrate(
    store: Store,
    cortexkitDb: Database | null = null,
    options: Partial<MigrateOpenCodeSessionToPiOptions> = {},
) {
    const result = migrateOpenCodeSessionToPi({
        opencodeDbPath: store.path,
        cortexkitDb,
        sessionId: CHAT,
        piSessionsRoot: join(tempDir(), "sessions"),
        ...options,
    });
    const entries = readFileSync(result.outputPath, "utf8")
        .trim()
        .split("\n")
        .map((line) => JSON.parse(line) as PiEntry);
    const contentOf = (entry: PiEntry | undefined) => {
        const [part] = entry?.message?.content ?? [];
        const text = part?.text ?? part?.thinking ?? part?.name ?? "";
        return text.startsWith("<!-- migrated from OpenCode") ? OPENING_NOTE : text;
    };
    /** The copied conversation without the note that starts every migrated chat. */
    const said = entries
        .filter((entry) => entry.type === "message")
        .slice(1)
        .map((entry) => `${entry.message?.role}: ${contentOf(entry)}`);
    const summaries = cortexkitDb
        ? (
              cortexkitDb
                  .prepare(
                      "SELECT title, start_message_id AS start, end_message_id AS end FROM compartments WHERE session_id = ? ORDER BY sequence",
                  )
                  .all(result.piSessionId) as Array<{ title: string; start: string; end: string }>
          ).map((row) => [
              row.title,
              ...[row.start, row.end].map((id) => contentOf(entries.find((e) => e.id === id))),
          ])
        : [];
    const facts = cortexkitDb
        ? (
              cortexkitDb
                  .prepare("SELECT content FROM session_facts WHERE session_id = ? ORDER BY id")
                  .all(result.piSessionId) as Array<{ content: string }>
          ).map((row) => row.content)
        : [];
    /** Provider and model of every copied answer. */
    const models = entries
        .filter((entry) => entry.message?.role === "assistant")
        .map(({ message }) => `${message?.provider}/${message?.model}`);
    return { result, entries, said, summaries, facts, models };
}

describe("a chat that went on in OpenCode 2", () => {
    it("arrives up to its newest message, with every kind of row", () => {
        const store = convertedStore();
        store.row("msg_5", 50, "user", { text: "look at this", files: [{ name: "plan.png" }] });
        store.row("msg_6", 51, "assistant", {
            model: { providerID: "openai", id: "gpt-6" },
            content: [
                { type: "reasoning", text: "let me see" },
                {
                    type: "tool",
                    id: "call_1",
                    name: "shell",
                    state: {
                        status: "completed",
                        input: { command: "ls" },
                        content: [
                            { type: "text", text: "a.ts" },
                            { type: "file", name: "shot.png", uri: "media:0", mime: "image/png" },
                        ],
                    },
                },
                {
                    type: "tool",
                    id: "call_2",
                    name: "read",
                    state: {
                        status: "error",
                        input: { path: "b.ts" },
                        error: { type: "tool.execution", message: "no such file" },
                    },
                },
                // Stopped while its input was still arriving.
                {
                    type: "tool",
                    id: "call_3",
                    name: "edit",
                    state: { status: "streaming", input: '{"path":"c.t' },
                },
                { type: "text", text: "newest answer" },
            ],
            tokens: { input: 7, output: 3, reasoning: 1, cache: { read: 5, write: 0 } },
        });
        store.row("msg_7", 52, "shell", { command: "pwd", output: { output: "/tmp/p" } });
        store.row("msg_8", 53, "synthetic", { text: "added by a plugin" });
        store.row("msg_9", 54, "synthetic", {
            text: "[Magic Context storage notice] only for the person",
        });
        store.row("msg_10", 55, "system", { text: "instructions of OpenCode" });
        store.row("msg_11", 56, "idle", { outcome: "succeeded" });

        const { result, said, entries } = migrate(store);
        expect(said).toEqual([
            "user: first question",
            "assistant: first answer",
            "user: second question",
            "assistant: second answer",
            "user: look at this",
            "user: <file omitted: plan.png>",
            "assistant: let me see",
            "assistant: shell",
            "toolResult: a.ts\n<file omitted: shot.png>",
            "assistant: read",
            "toolResult: no such file",
            "assistant: edit",
            "toolResult: ",
            "assistant: newest answer",
            "user: The following shell command was executed by the user:\n\nCommand:\npwd\n\nOutput:\n/tmp/p",
            "user: added by a plugin",
        ]);
        expect(result.sourceMessageCount).toBe(9);
        const results = entries.filter((entry) => entry.message?.role === "toolResult");
        expect(results.map((entry) => entry.message?.isError)).toEqual([false, true, false]);
        const calls = entries.flatMap((entry) => entry.message?.content ?? []);
        expect(calls.find((part) => part.name === "edit")).toMatchObject({ arguments: {} });
        expect(entries.at(-3)?.message?.usage).toMatchObject({ input: 7, cacheRead: 5 });
    });

    it("keeps the summaries and facts of both labels, each once and in order", () => {
        const store = convertedStore();
        store.row("msg_5", 50, "user", { text: "third question" });
        const context = contextStore();
        addSummary(context, "Old", ["msg_1", "msg_2"]);
        addSummary(context, "New", ["msg_3", "msg_4"], { harness: "opencode2" });
        addFact(context, "from before");
        addFact(context, "from before", { harness: "opencode2" });
        addFact(context, "from after", { harness: "opencode2" });

        const { summaries, facts } = migrate(store, context);
        expect(summaries).toEqual([
            ["Old", OPENING_NOTE, "first answer"],
            ["New", "second question", "second answer"],
        ]);
        expect(facts).toEqual(["from before", "from after"]);
    });

    it("copies the newest N messages, and only the summaries that they hold", () => {
        const store = convertedStore();
        store.row("msg_5", 50, "user", { text: "third question" });
        store.row("msg_6", 51, "system", { text: "instructions of OpenCode" });
        const context = contextStore();
        addSummary(context, "Old", ["msg_1", "msg_2"]);
        addSummary(context, "New", ["msg_3", "msg_4"], { harness: "opencode2" });

        const { result, said, summaries } = migrate(store, context, { maxMessages: 3 });
        expect(said).toEqual([
            "user: second question",
            "assistant: second answer",
            "user: third question",
        ]);
        expect(summaries).toEqual([["New", OPENING_NOTE, "second answer"]]);
        expect(result.sourceMessageCount).toBe(5);
    });

    it("keeps the place of messages that the conversion left out", () => {
        const store = new Store();
        store.session("session", CHAT);
        store.old("msg_1", 10, { role: "user" }, "question");
        // A command that started a subagent, and a message with the mark of an older plugin.
        store.old("msg_2", 20, { role: "user" }, { type: "subtask", prompt: "review" });
        store.old("msg_3", 30, { role: "user" }, "marked question", { type: "compaction" });
        store.old("msg_4", 40, { role: "assistant" }, "answer");
        store.old("msg_5", 50, { role: "user" }, "undone in OpenCode 2", { type: "compaction" });
        store.session("session_v2", CHAT, { time_updated: 60 });
        store.row("msg_1", 10, "user", { text: "question" });
        store.answer("msg_4", 40, "answer");
        store.row("msg_6", 60, "user", { text: "asked instead" });
        const context = contextStore();
        addSummary(context, "First", ["msg_1", "msg_1"]);
        addSummary(context, "Starts with the command", ["msg_2", "msg_4"]);

        const { said, summaries } = migrate(store, context);
        expect(said).toEqual([
            "user: question",
            "user: marked question",
            "assistant: answer",
            "user: asked instead",
        ]);
        expect(summaries).toEqual([
            ["First", OPENING_NOTE, "question"],
            ["Starts with the command", "marked question", "answer"],
        ]);
    });
});

describe("doctor migrate under Node", () => {
    // npx runs the published command on Node, whose SQLite module differs from Bun's.
    it("reads a chat from OpenCode 2's tables", () => {
        const store = convertedStore();
        const root = tempDir();
        const entry = join(root, "entry.ts");
        const bundle = join(root, "entry.mjs");
        const options = {
            opencodeDbPath: store.path,
            cortexkitDb: null,
            sessionId: CHAT,
            piSessionsRoot: join(root, "sessions"),
        };
        writeFileSync(
            entry,
            `import { migrateOpenCodeSessionToPi } from ${JSON.stringify(join(import.meta.dir, "migrate.ts"))};
             if (typeof globalThis.Bun !== "undefined") throw new Error("this must run in Node");
             const result = migrateOpenCodeSessionToPi(${JSON.stringify(options)});
             console.log("RESULT " + JSON.stringify(result));`,
        );
        const flags = ["--target", "node", "--format", "esm", "--external", "node:sqlite"];
        const build = spawnSync(process.execPath, ["build", entry, ...flags, "--outfile", bundle], {
            encoding: "utf8",
            windowsHide: true,
        });
        expect(build.status, build.stderr).toBe(0);
        const run = spawnSync("node", [bundle], {
            encoding: "utf8",
            windowsHide: true,
            env: { ...process.env, XDG_DATA_HOME: join(root, "data") },
        });
        const line = run.stdout.split("\n").find((text) => text.startsWith("RESULT "));
        expect(line, `${run.stdout}\n${run.stderr}`).toBeDefined();
        const result = JSON.parse(line?.slice("RESULT ".length) ?? "{}");
        expect(result.sourceMessageCount).toBe(4);
        expect(readFileSync(result.outputPath, "utf8")).toContain("second question");
    }, 120_000);
});

describe("where a chat is read from", () => {
    it("reads the old tables for a chat that OpenCode 2 doesn't hold", () => {
        const store = convertedStore();
        store.db.exec("DELETE FROM session_v2; DELETE FROM session_message;");
        expect(migrate(store).said).toEqual([
            "user: first question",
            "assistant: first answer",
            "user: second question",
            "assistant: second answer",
        ]);
        expect(() => migrate(store, null, { sessionId: "ses_none" })).toThrow(
            "OpenCode session not found: ses_none",
        );
    });

    it("reads the old tables when the person went back to OpenCode 1 and wrote there last", () => {
        const store = convertedStore();
        store.old("msg_9", 90, { role: "user" }, "written in OpenCode 1 again");
        expect(migrate(store).said.at(-1)).toBe("user: written in OpenCode 1 again");
    });

    it("reads the old tables while the conversion hasn't reached the messages", () => {
        const store = convertedStore();
        store.db.exec("DELETE FROM session_message");
        expect(migrate(store).said).toHaveLength(4);
    });

    it("finds a chat of a store that never saw OpenCode 1, and says when there is none", () => {
        const store = new Store(NEW_TABLES);
        store.session("session_v2", CHAT, { directory: "/tmp/started-here" });
        store.row("msg_1", 10, "user", { text: "started in OpenCode 2" });
        const { said, entries } = migrate(store);
        expect(said).toEqual(["user: started in OpenCode 2"]);
        expect(entries[0]?.cwd).toBe("/tmp/started-here");
        expect(() => migrate(store, null, { sessionId: "ses_none" })).toThrow(
            "OpenCode session not found: ses_none",
        );
    });

    it("finds a fork, and the words that a mark had replaced in its parent", () => {
        const store = convertedStore();
        const fork = (id: string, parent: string, prefix: string) => {
            store.session("session_v2", id, {
                fork_session_id: parent,
                fork_boundary: JSON.stringify({ type: "through", messageID: "any" }),
            });
            store.row(`${prefix}_0`, 10, "user", { text: "first question" }, id);
            store.answer(`${prefix}_1`, 20, "first answer", "claude-new", id);
            const mark = { status: "completed", summary: MARK_SUMMARY };
            store.row(`${prefix}_2`, 30, "compaction", mark, id);
        };
        fork("ses_fork", CHAT, "msg_a");
        fork("ses_fork_of_fork", "ses_fork", "msg_b");
        store.row("msg_c", 70, "user", { text: "only in the fork" }, "ses_fork_of_fork");
        const context = contextStore();
        addSummary(context, "Inherited", ["msg_b_0", "msg_b_2"], {
            harness: "opencode2",
            session: "ses_fork_of_fork",
        });

        const { said, summaries } = migrate(store, context, { sessionId: "ses_fork_of_fork" });
        expect(said).toEqual([
            "user: first question",
            "assistant: first answer",
            "user: second question",
            "user: only in the fork",
        ]);
        expect(summaries).toEqual([["Inherited", OPENING_NOTE, "second question"]]);
    });
});

describe("an undo that is still open", () => {
    const undo = (store: Store, table: "session" | "session_v2", place: object) =>
        store.db.prepare(`UPDATE ${table} SET revert = ?`).run(JSON.stringify(place));

    it("ends the copy in OpenCode 2, without the summaries and facts of what was undone", () => {
        const store = convertedStore();
        store.row("msg_5", 50, "user", { text: "wrong turn" });
        store.answer("msg_6", 60, "went the wrong way");
        store.row("msg_7", 61, "idle", { outcome: "succeeded" });
        undo(store, "session_v2", { messageID: "msg_5" });
        // The conversion drops an undo that was open, and OpenCode 2 shows those messages.
        undo(store, "session", { messageID: "msg_2" });
        const context = contextStore();
        addSummary(context, "Stands", ["msg_1", "msg_2"], { createdAt: 5 });
        addSummary(context, "Reaches past", ["msg_3", "msg_5"], {
            harness: "opencode2",
            createdAt: 9,
        });
        addFact(context, "known before", { createdAt: 5 });
        addFact(context, "learned with the undone part", { createdAt: 9 });

        const { result, said, summaries, facts } = migrate(store, context);
        expect(said).toEqual([
            "user: first question",
            "assistant: first answer",
            "user: second question",
            "assistant: second answer",
        ]);
        expect(summaries).toEqual([["Stands", OPENING_NOTE, "first answer"]]);
        expect(facts).toEqual(["known before"]);
        expect(result.sourceMessageCount).toBe(4);
        expect(result.undoneMessageCount).toBe(2);
    });

    it("ends the copy at a message that the conversion had made a compaction", () => {
        const store = convertedStore();
        undo(store, "session_v2", { messageID: "msg_3" });
        expect(migrate(store).said).toEqual(["user: first question", "assistant: first answer"]);
    });

    it("counts the newest N messages from the undo on back", () => {
        const store = convertedStore();
        undo(store, "session_v2", { messageID: "msg_4" });
        expect(migrate(store, null, { maxMessages: 2 }).said).toEqual([
            "assistant: first answer",
            "user: second question",
        ]);
    });

    describe("in OpenCode 1", () => {
        function store(place: object): Store {
            const made = new Store(OLD_TABLES);
            made.session("session", CHAT);
            made.old("msg_1", 10, { role: "user" }, "question");
            made.old("msg_2", 20, { role: "assistant" }, "kept", "undone", "undone, too");
            made.old("msg_3", 30, { role: "user" }, "next");
            undo(made, "session", place);
            return made;
        }

        it("leaves out the message that it names and all after it", () => {
            const { result, said } = migrate(store({ messageID: "msg_2" }));
            expect(said).toEqual(["user: question"]);
            expect(result.undoneMessageCount).toBe(2);
        });

        it("keeps the start of a message of which only the end was undone", () => {
            const context = contextStore();
            addSummary(context, "Stands", ["msg_1", "msg_1"]);
            addSummary(context, "Tells of the end", ["msg_2", "msg_2"]);
            const { said, summaries } = migrate(
                store({ messageID: "msg_2", partID: "prt_msg_2_1" }),
                context,
            );
            expect(said).toEqual(["user: question", "assistant: kept"]);
            expect(summaries).toEqual([["Stands", OPENING_NOTE, "question"]]);
        });

        it("copies everything when the message that it names is gone", () => {
            expect(migrate(store({ messageID: "msg_gone" })).said).toHaveLength(5);
        });
    });
});

describe("the model that the copied chat opens with", () => {
    /** What Pi's own code reads from the file when it opens the chat. */
    async function piModel(path: string) {
        const piPlugin = join(import.meta.dir, "../../../pi-plugin");
        const { SessionManager } = await import(
            Bun.resolveSync("@earendil-works/pi-coding-agent", piPlugin)
        );
        return SessionManager.open(path).buildSessionContext().model;
    }

    it("is the newest one of the chat for Pi, under Pi's name for the provider", async () => {
        const store = convertedStore();
        store.answer("msg_5", 50, "newest answer", "gpt-6");
        const { result, models, entries } = migrate(store);
        expect(models).toEqual([
            "openai-codex/claude-new",
            "openai-codex/claude-new",
            "openai-codex/gpt-6",
        ]);
        const newest = { provider: "openai-codex", modelId: "gpt-6" };
        expect(entries[1]).toMatchObject({ type: "model_change", ...newest });
        expect(await piModel(result.outputPath)).toEqual(newest);
    });

    it("is known for answers without a model, and for a chat without any answer", async () => {
        const store = new Store(OLD_TABLES);
        store.session("session", CHAT);
        store.old("msg_1", 10, { role: "assistant" }, "says nothing about its model");
        store.old("msg_2", 20, { role: "assistant", ...MODEL }, "answer");
        const mark = { providerID: "magic-context", modelID: "magic-context", summary: true };
        store.old("msg_3", 30, { role: "assistant", ...mark }, MARK_SUMMARY);
        const model = "anthropic/claude-old";
        const known = { provider: "anthropic", modelId: "claude-old" };
        const { result, models } = migrate(store);
        // The mark names no model that the chat used, and its sentence isn't copied.
        expect(models).toEqual([model, model]);
        expect(readFileSync(result.outputPath, "utf8")).not.toContain("Compacted by");
        expect(await piModel(result.outputPath)).toEqual(known);

        store.db.exec("DELETE FROM message");
        store.old("msg_4", 40, { role: "user", model: MODEL }, "not answered yet");
        expect(await piModel(migrate(store).result.outputPath)).toEqual(known);
    });

    it("stands in the fields that Oh My Pi reads", () => {
        const store = new Store(OLD_TABLES);
        store.session("session", CHAT);
        store.old("msg_1", 10, { role: "user" }, "question");
        const zen = { providerID: "opencode", modelID: "vendor/model" };
        store.old("msg_2", 20, { role: "assistant", ...zen }, "answer");
        const { entries, models } = migrate(store, null, { targetHarness: "omp" });
        // Oh My Pi's `buildSessionContext` (session/session-context.ts) goes from the newest
        // entry back over `parentId`. It takes `model` from a `model_change` without a
        // `role`, and only without one `provider` and `model` from the answers.
        const [, change, first] = entries;
        expect(change).toMatchObject({ type: "model_change", model: "opencode-zen/vendor/model" });
        expect(change).not.toHaveProperty("role");
        expect(first?.parentId).toBe(change?.id);
        expect(models).toEqual(["opencode-zen/vendor/model"]);
    });
});

describe("the chat's own notes", () => {
    it("arrive with it, each pointing to the message that it was written after", () => {
        const store = convertedStore();
        store.row("msg_5", 50, "user", { text: "third question" });
        const context = contextStore();
        context.exec(`CREATE TABLE notes (
            id INTEGER PRIMARY KEY, type TEXT, status TEXT, content TEXT, session_id TEXT,
            project_path TEXT, created_at INTEGER, updated_at INTEGER, harness TEXT,
            anchor_ordinal INTEGER
        )`);
        const add = (
            content: string,
            { type = "session", status = "active", session = CHAT, createdAt = 1, anchor = 1 } = {},
        ) =>
            context
                .prepare(
                    `INSERT INTO notes (type, status, content, session_id, created_at, updated_at, harness, anchor_ordinal)
                     VALUES (?, ?, ?, ?, ?, 99, 'opencode', ?)`,
                )
                .run(type, status, content, session, createdAt, anchor || null);
        add("written after the second question", { createdAt: 35, anchor: 700 });
        add("written before everything", { createdAt: 5 });
        add("points nowhere", { createdAt: 60, anchor: 0 });
        add("done", { status: "dismissed" });
        add("of the project", { type: "smart", status: "active" });
        add("of another chat", { session: "ses_other" });

        const { result, entries } = migrate(store, context, { targetHarness: "omp" });
        expect(result.notesCopied).toBe(3);
        const copied = context
            .prepare(
                "SELECT content, type, status, harness, created_at AS created, anchor_ordinal AS anchor FROM notes WHERE session_id = ? ORDER BY id",
            )
            .all(result.piSessionId) as Array<{ content: string; anchor: number | null }>;
        const common = { type: "session", status: "active", harness: "omp" };
        const question = entries.find(
            (entry) => entry.message?.content[0]?.text === "second question",
        );
        const anchor = convertEntriesToRawMessages(entries).find(
            (message) => message.id === question?.id,
        )?.ordinal;
        expect(anchor).toBeNumber();
        expect(copied).toEqual([
            { ...common, content: "written after the second question", created: 35, anchor },
            { ...common, content: "written before everything", created: 5, anchor: null },
            { ...common, content: "points nowhere", created: 60, anchor: null },
        ] as never);
        // The chat in OpenCode keeps its own.
        expect(
            context.prepare("SELECT COUNT(*) AS n FROM notes WHERE session_id = ?").get(CHAT),
        ).toEqual({ n: 5 });
    });
});
