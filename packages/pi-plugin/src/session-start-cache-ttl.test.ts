import { expect, it, mock, spyOn } from "bun:test";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import {
	clearSession,
	getOrCreateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import {
	openDatabase,
	resolveDatabasePath,
} from "@magic-context/core/features/magic-context/storage-db";
import * as logger from "@magic-context/core/shared/logger";
import * as sqlite from "@magic-context/core/shared/sqlite";
import { Database } from "@magic-context/core/shared/sqlite";
import {
	cleanupTestTempDir,
	createTestTempDir,
} from "@magic-context/core/shared/test-temp-dir";
import { startSqliteRetryClock } from "../../plugin/src/shared/sqlite-busy-test-support";
import magicContextPiExtension from "./index";
import { PI_CONTEXT_BUDGET } from "./pi-context-budget";
import * as tagSnapshot from "./tag-snapshot-pi";
import { assistantMessage, fakeContext, userMessage } from "./test-utils.test";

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
	parentSession?: string | null,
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
	const messages =
		parentSession !== undefined
			? [
					userMessage("The parent's question", 1),
					assistantMessage("The parent's answer", 2),
					userMessage("The clone's new question", 3),
				]
			: [userMessage("A new Pi session", 1)];
	const fake = fakeContext(
		sessionId,
		root,
		messages.map((_, index) => `entry-${index + 1}`),
		messages,
	);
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
			getLeafId: () => `entry-${messages.length}`,
			...(parentSession !== undefined && {
				getHeader: () => ({ parentSession }),
			}),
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

const cloneParent = "8e8126ad-a62e-4e16-adc2-fd300ccde0f6";
const inheritedTitle = "Summary from the parent session";

function seedCloneParent(db: Database): void {
	db.prepare(
		`INSERT INTO compartments
		 (session_id, sequence, start_message, end_message, start_message_id,
		  end_message_id, title, content, created_at, harness)
		 VALUES (?, 1, 1, 2, 'entry-1', 'entry-2', ?, 'Inherited history', 1000, 'pi')`,
	).run(cloneParent, inheritedTitle);
	insertCloneTag(db, cloneParent, "entry-1", 37);
}

function cloneSummaries(db: Database, sessionId: string) {
	return db
		.prepare("SELECT title FROM compartments WHERE session_id = ?")
		.all(sessionId);
}

function insertCloneTag(
	db: Database,
	sessionId: string,
	messageId: string,
	tag: number,
): void {
	db.prepare(
		`INSERT INTO tags (session_id, message_id, type, status, byte_size, tag_number, harness)
		 VALUES (?, ?, 'message', 'active', 8, ?, 'pi')`,
	).run(sessionId, messageId, tag);
}

function cloneTagNumbers(db: Database, sessionId: string) {
	return db
		.prepare(
			"SELECT tag_number FROM tags WHERE session_id = ? ORDER BY tag_number",
		)
		.all(sessionId);
}

const startEvent = { reason: "startup" };
const beforeEvent = { systemPrompt: "Fixture system prompt" };

async function withClone(
	sessionId: string,
	test: Parameters<typeof withSession>[1],
	agent: "main" | "sub" = "sub",
) {
	await withSession(
		sessionId,
		async (fixture) => {
			seedCloneParent(fixture.db);
			try {
				await test(fixture);
			} finally {
				clearSession(fixture.db, cloneParent);
			}
		},
		{ kind: agent },
		cloneParent,
	);
}

it("retries clone inheritance at before_agent_start after a busy session_start", async () => {
	const sessionId = "clone-start-busy-only";
	await withClone(
		sessionId,
		async ({ db, emit }) => {
			await whileSessionStoreIsBusy(db, async () => {
				await emit("session_start", startEvent);
				expect(cloneSummaries(db, sessionId)).toEqual([]);
			});
			await emit("before_agent_start", beforeEvent);
			expect(cloneSummaries(db, sessionId)).toEqual([
				{ title: inheritedTitle },
			]);
		},
		"main",
	);
});

it("inherits on a clone's first before_agent_start and keeps it primary", async () => {
	const sessionId = "clone-first-before-agent-start";
	await withClone(sessionId, async ({ db, emit }) => {
		await emit("before_agent_start", beforeEvent);
		expect(cloneSummaries(db, sessionId)).toEqual([{ title: inheritedTitle }]);
		expect(storedRole(db, sessionId)).toEqual({ is_subagent: 0 });
	});
});

it("copies on a free session_start before any turn and does not copy again", async () => {
	const sessionId = "clone-first-free-start";
	await withClone(sessionId, async ({ db, emit }) => {
		const log = spyOn(logger, "log");
		try {
			await emit("session_start", startEvent);
			expect(cloneSummaries(db, sessionId)).toEqual([
				{ title: inheritedTitle },
			]);
			expect(cloneTagNumbers(db, sessionId)).toEqual([{ tag_number: 37 }]);
			await emit("before_agent_start", beforeEvent);
			expect(
				log.mock.calls
					.filter(([line]) => line.includes("clone-inheritance:"))
					.map(([line]) => line),
			).toEqual([
				expect.stringContaining(
					`migrated compartments=1 tags=1 notes=0 facts=0 source=${cloneParent} dest=${sessionId}`,
				),
			]);
		} finally {
			log.mockRestore();
		}
	});
});

it("copies in writer admission when context is the first event", async () => {
	const sessionId = "clone-context-first";
	await withClone(sessionId, async ({ db, emit, messages }) => {
		expect(storedRole(db, sessionId)).toBeNull();
		let insideAdmission = false;
		const acquire = sqlite.withAsyncPrivilegedWriter;
		const admission = spyOn(
			sqlite,
			"withAsyncPrivilegedWriter",
		).mockImplementation((database, operation, options) =>
			acquire(
				database,
				() => {
					insideAdmission = true;
					try {
						return operation();
					} finally {
						insideAdmission = false;
					}
				},
				options,
			),
		);
		const prepare = db.prepare.bind(db);
		const copyLocations: boolean[] = [];
		const statements = spyOn(db, "prepare").mockImplementation((sql) => {
			if (sql.startsWith("INSERT INTO compartments"))
				copyLocations.push(insideAdmission);
			return prepare(sql);
		});
		try {
			const [prepared] = await emit("context", { messages });
			expect(copyLocations).toEqual([true]);
			expect(cloneSummaries(db, sessionId)).toEqual([
				{ title: inheritedTitle },
			]);
			expect(cloneTagNumbers(db, sessionId)[0]).toEqual({ tag_number: 37 });
			expect(storedRole(db, sessionId)).toEqual({ is_subagent: 0 });
			expect(JSON.stringify(prepared)).toContain("<session-history");
		} finally {
			statements.mockRestore();
			admission.mockRestore();
		}
	});
});

it("settles a first before_agent_start without a parent silently", async () => {
	await withSession(
		"clone-no-parent-before-start",
		async ({ db, emit }) => {
			const log = spyOn(logger, "log");
			const statements = spyOn(db, "exec");
			try {
				await emit("before_agent_start", beforeEvent);
				// The existing system-prompt metadata bootstrap is the only transaction.
				expect(statements.mock.calls.flat()).toEqual([
					"BEGIN IMMEDIATE",
					"COMMIT",
				]);
				expect(
					log.mock.calls.filter(([line]) =>
						line.includes("clone-inheritance:"),
					),
				).toHaveLength(0);
			} finally {
				statements.mockRestore();
				log.mockRestore();
			}
		},
		undefined,
		null,
	);
});

it("admits an owed clone after both lifecycle attempts were busy, even with lifecycle metadata", async () => {
	const sessionId = "clone-busy-start-and-before";
	await withClone(sessionId, async ({ db, emit, messages }) => {
		await whileSessionStoreIsBusy(db, async () => {
			await emit("session_start", startEvent);
			await emit("before_agent_start", beforeEvent);
			expect(cloneSummaries(db, sessionId)).toEqual([]);
			expect(storedRole(db, sessionId)).toBeNull();
		});
		// An ordinary startup write (for example restoring todos) can create this row.
		getOrCreateSessionMeta(db, sessionId);
		const [prepared] = await emit("context", { messages });
		expect(cloneSummaries(db, sessionId)).toEqual([{ title: inheritedTitle }]);
		expect(storedRole(db, sessionId)).toEqual({ is_subagent: 0 });
		expect(JSON.stringify(prepared)).toContain("<session-history");
	});
});

it("keeps the previous session file ancestry of a busy branch transition", async () => {
	const sessionId = "clone-busy-transition";
	const { dir } = createTestTempDir("pi-clone-transition");
	try {
		const previousSessionFile = join(dir, "parent.jsonl");
		writeFileSync(
			previousSessionFile,
			`${JSON.stringify({ type: "session", id: cloneParent })}\n`,
		);
		await withSession(
			sessionId,
			async ({ db, emit }) => {
				seedCloneParent(db);
				try {
					await whileSessionStoreIsBusy(db, async () => {
						await emit("session_branch", {
							reason: "branch",
							previousSessionFile,
						});
					});
					await emit("before_agent_start", beforeEvent);
					expect(cloneSummaries(db, sessionId)).toEqual([
						{ title: inheritedTitle },
					]);
				} finally {
					clearSession(db, cloneParent);
				}
			},
			{ kind: "main" },
			null,
		);
	} finally {
		cleanupTestTempDir(dir);
	}
});

it("reads the branch header after a session_branch event with no reason", async () => {
	const sessionId = "clone-reasonless-branch";
	const { dir } = createTestTempDir("pi-clone-reasonless-branch");
	try {
		const previousSessionFile = join(dir, "parent.jsonl");
		writeFileSync(
			previousSessionFile,
			`${JSON.stringify({ type: "session", id: cloneParent })}\n`,
		);
		await withSession(
			sessionId,
			async ({ db, emit }) => {
				seedCloneParent(db);
				try {
					await emit("session_branch", { previousSessionFile });
					expect(cloneSummaries(db, sessionId)).toEqual([]);
					await emit("before_agent_start", beforeEvent);
					expect(cloneSummaries(db, sessionId)).toEqual([
						{ title: inheritedTitle },
					]);
					expect(cloneTagNumbers(db, sessionId)).toEqual([{ tag_number: 37 }]);
				} finally {
					clearSession(db, cloneParent);
				}
			},
			{ kind: "main" },
			previousSessionFile,
		);
	} finally {
		cleanupTestTempDir(dir);
	}
});

it("leaves inheritance owed after a busy admission BEGIN and copies on the next pass", async () => {
	const sessionId = "clone-busy-admission";
	await withClone(sessionId, async ({ db, emit, messages }) => {
		await whileSessionStoreIsBusy(db, async () => {
			await emit("session_start", startEvent);
			await emit("before_agent_start", beforeEvent);
			const clock = startSqliteRetryClock();
			let busyBegins = 0;
			const acquire = sqlite.withAsyncPrivilegedWriter;
			const admission = spyOn(
				sqlite,
				"withAsyncPrivilegedWriter",
			).mockImplementation((database, operation, options) =>
				acquire(database, operation, {
					...options,
					beforeRetry(error) {
						busyBegins++;
						clock.elapse(PI_CONTEXT_BUDGET.writerMs);
						return options.beforeRetry?.(error);
					},
				}),
			);
			try {
				await expect(emit("context", { messages })).rejects.toMatchObject({
					code: "PI_STORAGE_BUSY",
				});
				expect(busyBegins).toBe(1);
				expect(cloneSummaries(db, sessionId)).toEqual([]);
				expect(cloneTagNumbers(db, sessionId)).toEqual([]);
			} finally {
				admission.mockRestore();
				clock.restore();
			}
		});
		await emit("context", { messages });
		expect(cloneSummaries(db, sessionId)).toEqual([{ title: inheritedTitle }]);
	});
});

it("keeps inheritance owed if admission COMMIT rolls back the copy", async () => {
	const sessionId = "clone-rollback-admission";
	await withClone(sessionId, async ({ db, emit, messages }) => {
		await whileSessionStoreIsBusy(db, async () => {
			await emit("session_start", startEvent);
		});
		const exec = db.exec.bind(db);
		let failedCommits = 0;
		const statements = spyOn(db, "exec").mockImplementation((sql, ...args) => {
			if (
				sql === "COMMIT" &&
				failedCommits === 0 &&
				cloneSummaries(db, sessionId).length === 1
			) {
				failedCommits++;
				throw Object.assign(new Error("fixture failed COMMIT"), {
					code: "SQLITE_BUSY",
				});
			}
			return exec(sql, ...args);
		});
		const log = spyOn(logger, "log");
		try {
			await expect(emit("context", { messages })).rejects.toMatchObject({
				code: "PI_STORAGE_BUSY",
			});
			expect(failedCommits).toBe(1);
			expect(cloneSummaries(db, sessionId)).toEqual([]);
			expect(cloneTagNumbers(db, sessionId)).toEqual([]);
			expect(
				log.mock.calls.filter(([line]) =>
					line.includes("clone-inheritance: migrated"),
				),
			).toHaveLength(0);
		} finally {
			statements.mockRestore();
			log.mockRestore();
		}
		await emit("context", { messages });
		expect(cloneSummaries(db, sessionId)).toEqual([{ title: inheritedTitle }]);
		expect(storedRole(db, sessionId)).toEqual({ is_subagent: 0 });
	});
});

it("does not owe inheritance for a busy metadata-only resume", async () => {
	const sessionId = "clone-resume-meta-only";
	await withClone(sessionId, async ({ db, emit }) => {
		getOrCreateSessionMeta(db, sessionId);
		const log = spyOn(logger, "log");
		try {
			await whileSessionStoreIsBusy(db, async () => {
				await emit("session_start", startEvent);
			});
			await emit("before_agent_start", beforeEvent);
			expect(cloneSummaries(db, sessionId)).toEqual([]);
			expect(cloneTagNumbers(db, sessionId)).toEqual([]);
			expect(
				log.mock.calls
					.filter(([line]) => line.includes("clone-inheritance:"))
					.map(([line]) => line),
			).toEqual([
				expect.stringContaining(
					`failed source=${cloneParent} dest=${sessionId} stage=copy-state`,
				),
			]);
		} finally {
			log.mockRestore();
		}
	});
});

it("refuses an owed copy when a second connection added a destination tag", async () => {
	const sessionId = "clone-guard-tag-after-busy";
	await withClone(sessionId, async ({ db, emit }) => {
		await whileSessionStoreIsBusy(db, async (writer) => {
			await emit("session_start", startEvent);
			insertCloneTag(writer, sessionId, "tag-from-another-process", 42);
			writer.exec("COMMIT");
		});
		await emit("before_agent_start", beforeEvent);
		expect(cloneSummaries(db, sessionId)).toEqual([]);
		expect(cloneTagNumbers(db, sessionId)).toEqual([{ tag_number: 42 }]);
		expect(storedRole(db, sessionId)).toEqual({ is_subagent: 1 });
	});
});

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
