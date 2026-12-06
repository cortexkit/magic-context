import { expect, it, mock, spyOn } from "bun:test";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { clearSession } from "@magic-context/core/features/magic-context/storage";
import {
	openDatabase,
	resolveDatabasePath,
} from "@magic-context/core/features/magic-context/storage-db";
import * as logger from "@magic-context/core/shared/logger";
import { Database } from "@magic-context/core/shared/sqlite";
import {
	cleanupTestTempDir,
	createTestTempDir,
} from "@magic-context/core/shared/test-temp-dir";
import magicContextPiExtension from "./index";
import * as tagSnapshot from "./tag-snapshot-pi";
import { fakeContext, userMessage } from "./test-utils.test";

const skipped = "session_start: cache TTL seed skipped (storage busy)";

async function withSession(
	sessionId: string,
	test: (fixture: {
		db: Database;
		emit: (
			event: string,
			payload?: object,
			activeSessionId?: string,
		) => Promise<unknown[]>;
		messages: ReturnType<typeof userMessage>[];
		notify: ReturnType<typeof mock>;
	}) => Promise<void>,
	agent?: { kind: "main" | "sub" },
) {
	const root = createTestTempDir("pi-start-cache-ttl-").dir;
	const originalConfigHome = process.env.XDG_CONFIG_HOME;
	const db = openDatabase({ nativeTurnDeadlines: true });
	if (!db) throw new Error("Expected a fixture database");
	const handlers = new Map<
		string,
		Array<(event: unknown, ctx: unknown) => unknown>
	>();
	const pi = {
		events: { on: () => () => {} },
		on: (event: string, handler: (event: unknown, ctx: unknown) => unknown) =>
			handlers.set(event, [...(handlers.get(event) ?? []), handler]),
		registerTool: () => {},
		getActiveTools: () => [],
		setActiveTools: () => {},
		registerFlag: () => {},
		registerCommand: () => {},
		registerEntryRenderer: () => {},
	} as unknown as ExtensionAPI;
	const notify = mock(() => {});
	const messages = [userMessage("A new Pi session", 1)];
	const fake = fakeContext(sessionId, root, ["entry-1"], messages);
	const ctx = {
		...fake,
		agent,
		model: {
			provider: "anthropic",
			id: "claude-sonnet-5.5",
			contextWindow: 100_000,
		},
		getSystemPrompt: () => "Pi session test system prompt",
		sessionManager: {
			...fake.sessionManager,
			getLeafId: () => "entry-1",
		},
		ui: { notify, setStatus: () => {} },
	};
	async function emit(
		event: string,
		payload: object = {},
		activeSessionId = sessionId,
	) {
		const registered = handlers.get(event);
		if (!registered?.length) throw new Error(`No handlers for ${event}`);
		const active =
			activeSessionId === sessionId
				? ctx
				: {
						...ctx,
						sessionManager: {
							...ctx.sessionManager,
							getSessionId: () => activeSessionId,
						},
					};
		const results: unknown[] = [];
		for (const handler of registered)
			results.push(await handler(payload, active));
		return results;
	}
	try {
		process.env.XDG_CONFIG_HOME = join(root, "config");
		mkdirSync(join(root, "config", "cortexkit"), { recursive: true });
		writeFileSync(
			join(root, "config", "cortexkit", "magic-context.jsonc"),
			JSON.stringify({ cache_ttl: "1h", dreamer: { disable: true } }),
		);
		await magicContextPiExtension(pi);
		try {
			await test({ db, emit, messages, notify });
		} finally {
			await emit("session_shutdown");
		}
	} finally {
		clearSession(db, sessionId);
		if (originalConfigHome === undefined) delete process.env.XDG_CONFIG_HOME;
		else process.env.XDG_CONFIG_HOME = originalConfigHome;
		cleanupTestTempDir(root);
	}
}

it("skips a busy Pi startup TTL seed, still prewarms, and saves the TTL on the next context pass", async () => {
	const sessionId = "pi-start-busy-cache-ttl";
	await withSession(sessionId, async ({ db, emit, messages, notify }) => {
		const locker = new Database(resolveDatabasePath().dbPath);
		const log = spyOn(logger, "sessionLog");
		const prewarm = spyOn(tagSnapshot, "prewarmPiTagSnapshot");
		const meta = () =>
			db
				.prepare("SELECT cache_ttl FROM session_meta WHERE session_id = ?")
				.get(sessionId);
		const logs = () =>
			log.mock.calls.filter(
				([id, message]) => id === sessionId && message === skipped,
			);
		const { timeout } = db.prepare("PRAGMA busy_timeout").get() as {
			timeout: number;
		};
		try {
			db.exec("PRAGMA busy_timeout=1");
			locker.exec("BEGIN IMMEDIATE");
			await emit("session_start", { reason: "startup" });
			expect(logs()).toHaveLength(1);
			expect(prewarm.mock.calls).toEqual([[db, sessionId, "pass"]]);
			expect(notify).not.toHaveBeenCalled();
			expect(meta()).toBeNull();
			locker.exec("ROLLBACK");

			const [prepared] = await emit("context", { messages });
			expect(prepared).toEqual({ messages: expect.any(Array) });
			expect(meta()).toEqual({ cache_ttl: "1h" });
			expect(logs()).toHaveLength(1);
		} finally {
			locker.close();
			db.exec(`PRAGMA busy_timeout=${timeout}`);
			prewarm.mockRestore();
			log.mockRestore();
		}
	});
});

it("still rejects Pi session_start when the TTL seed hits a non-busy SQLite error", async () => {
	await withSession("pi-start-failed-cache-ttl", async ({ db, emit }) => {
		db.exec(`CREATE TEMP TRIGGER fail_pi_ttl_seed BEFORE INSERT ON session_meta
			BEGIN SELECT RAISE(ABORT, 'fixture rejected TTL seed'); END`);
		try {
			await expect(
				emit("session_start", { reason: "startup" }),
			).rejects.toThrow("fixture rejected TTL seed");
		} finally {
			db.exec("DROP TRIGGER fail_pi_ttl_seed");
		}
	});
});

it("retries a spawned session's busy startup identity write at before_agent_start", async () => {
	const sessionId = "pi-start-busy-spawned-identity";
	await withSession(
		sessionId,
		async ({ db, emit, messages }) => {
			const writer = new Database(resolveDatabasePath().dbPath);
			const { timeout } = db.prepare("PRAGMA busy_timeout").get() as {
				timeout: number;
			};
			const role = () =>
				db
					.prepare("SELECT is_subagent FROM session_meta WHERE session_id = ?")
					.get(sessionId);
			try {
				db.exec("PRAGMA busy_timeout=1");
				writer.exec("BEGIN IMMEDIATE");
				await emit("session_start", { reason: "startup" });
				expect(role()).toBeNull();
				writer.exec("ROLLBACK");

				await emit("before_agent_start", {
					systemPrompt: "Fixture system prompt",
				});
				expect(role()).toEqual({ is_subagent: 1 });
				const [prepared] = await emit("context", { messages });
				expect(prepared).toEqual({ messages: expect.any(Array) });
				expect(JSON.stringify(prepared)).not.toContain("<session-history");
			} finally {
				writer.close();
				db.exec(`PRAGMA busy_timeout=${timeout}`);
			}
		},
		{ kind: "sub" },
	);
});

async function whileSessionStoreIsBusy(
	db: Database,
	run: (writer: Database) => Promise<void>,
) {
	const writer = new Database(resolveDatabasePath().dbPath);
	const { timeout } = db.prepare("PRAGMA busy_timeout").get() as {
		timeout: number;
	};
	try {
		db.exec("PRAGMA busy_timeout=1");
		writer.exec("BEGIN IMMEDIATE");
		await run(writer);
	} finally {
		writer.close();
		db.exec(`PRAGMA busy_timeout=${timeout}`);
	}
}

function storedRole(db: Database, sessionId: string) {
	return db
		.prepare("SELECT is_subagent FROM session_meta WHERE session_id = ?")
		.get(sessionId);
}

it("forgets a busy spawned identity on shutdown before a primary reuses the id", async () => {
	const sessionId = "pi-start-busy-shutdown-reused-main";
	await withSession(
		sessionId,
		async ({ db, emit }) => {
			await whileSessionStoreIsBusy(db, async () => {
				await emit("session_start", { reason: "startup" });
				expect(storedRole(db, sessionId)).toBeNull();
			});
		},
		{ kind: "sub" },
	);
	await withSession(
		sessionId,
		async ({ db, emit }) => {
			await emit("session_start", { reason: "startup" });
			expect(storedRole(db, sessionId)).toEqual({ is_subagent: 0 });
		},
		{ kind: "main" },
	);
});

it("observes a new child after shutdown even if the reused id was already checked as primary", async () => {
	const sessionId = "pi-start-shutdown-reused-sub";
	await withSession(
		sessionId,
		async ({ db, emit }) => {
			await emit("session_start", { reason: "startup" });
			expect(storedRole(db, sessionId)).toEqual({ is_subagent: 0 });
		},
		{ kind: "main" },
	);
	await withSession(
		sessionId,
		async ({ db, emit }) => {
			await emit("session_start", { reason: "startup" });
			expect(storedRole(db, sessionId)).toEqual({ is_subagent: 1 });
		},
		{ kind: "sub" },
	);
});

it("keeps a busy spawned identity across an OMP switch and writes it on return", async () => {
	const sessionId = "pi-start-busy-switch-outgoing";
	const otherId = "pi-start-busy-switch-incoming";
	await withSession(
		sessionId,
		async ({ db, emit, messages }) => {
			await whileSessionStoreIsBusy(db, async () => {
				await emit("session_start", { reason: "startup" });
				expect(storedRole(db, sessionId)).toBeNull();
			});
			await emit("session_before_switch", { reason: "resume" });
			await emit("session_switch", { reason: "resume" }, otherId);
			await emit("session_before_switch", { reason: "resume" }, otherId);
			await emit("session_switch", { reason: "resume" });
			expect(storedRole(db, sessionId)).toBeNull();

			// OMP does not emit a second session_start on return.
			const [prepared] = await emit("context", { messages });
			expect(prepared).toEqual({ messages: expect.any(Array) });
			expect(storedRole(db, sessionId)).toEqual({ is_subagent: 1 });
		},
		{ kind: "sub" },
	);
});
