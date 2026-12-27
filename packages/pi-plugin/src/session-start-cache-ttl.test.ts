import { expect, it, jest, mock, spyOn } from "bun:test";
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
import * as cloneInheritance from "./clone-inheritance";
import * as contextHandler from "./context-handler";
import magicContextPiExtension from "./index";
import {
	PI_CONTEXT_BUDGET,
	PiContextSupersededError,
} from "./pi-context-budget";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import * as staleBuildNotice from "./stale-build-notice";
import * as tagSnapshot from "./tag-snapshot-pi";
import { PiTagHydrationError } from "./tag-snapshot-worker-client-pi";
import { assistantMessage, fakeContext, userMessage } from "./test-utils.test";

const skipped = "session_start: cache TTL seed skipped (storage busy)";

type ToolActivation = (apply: () => void) => void | Promise<void>;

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
		readHeader: () => { parentSession: string | null | undefined };
		readToolRoster: () => string;
	}) => Promise<void>,
	agent?: { kind: "main" | "sub" },
	parentSession?: string | null,
	activateTools?: ToolActivation,
) {
	const root = createTestTempDir("pi-start-cache-ttl-").dir;
	const originalConfigHome = process.env.XDG_CONFIG_HOME;
	const db = openDatabase({ nativeTurnDeadlines: true });
	if (!db) throw new Error("Expected a fixture database");
	const handlers = new Map<
		string,
		Array<(event: unknown, ctx: unknown) => unknown>
	>();
	let activeTools: string[] = [];
	const readToolRoster = () => activeTools.join(", ");
	const pi = {
		events: { on: () => () => {} },
		on: (event: string, handler: (event: unknown, ctx: unknown) => unknown) =>
			handlers.set(event, [...(handlers.get(event) ?? []), handler]),
		registerTool: ({ name }: { name: string }) => {
			if (activateTools) activeTools.push(name);
		},
		getActiveTools: () => activeTools,
		setActiveTools: (names: string[]) =>
			activateTools?.(() => {
				activeTools = names;
			}),
		registerFlag: () => {},
		registerCommand: () => {},
		registerEntryRenderer: () => {},
	} as unknown as ExtensionAPI;
	const notify = mock(() => {});
	const readHeader = mock(() => ({ parentSession }));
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
				getHeader: readHeader,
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
			JSON.stringify({
				cache_ttl: "1h",
				dreamer: { disable: true },
				...(activateTools && { memory: { enabled: false } }),
			}),
		);
		await magicContextPiExtension(pi);
		try {
			await test({ db, emit, messages, notify, readHeader, readToolRoster });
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

function withToolActivation(
	sessionId: string,
	activateTools: ToolActivation,
	test: Parameters<typeof withSession>[1],
) {
	return withSession(sessionId, test, undefined, undefined, activateTools);
}

it("waits for async tool activation before the first request reads the tool roster", async () => {
	const activation = Promise.withResolvers<void>();
	const applyAfterRelease = mock((apply: () => void) =>
		activation.promise.then(apply),
	);
	await withToolActivation(
		"pi-start-async-tools",
		applyAfterRelease,
		async ({ emit, readToolRoster }) => {
			expect(readToolRoster()).toContain("ctx_memory");
			let firstRequestRoster: string | undefined;
			const firstRequest = emit("session_start", { reason: "startup" }).then(
				() => {
					firstRequestRoster = readToolRoster();
				},
			);
			try {
				await afterQueuedImmediates();
				expect(applyAfterRelease).toHaveBeenCalledTimes(1);
				expect(firstRequestRoster).toBeUndefined();
			} finally {
				activation.resolve();
				await firstRequest;
			}
			expect(firstRequestRoster).toContain("ctx_search");
			expect(firstRequestRoster).not.toContain("ctx_memory");
		},
	);
});

it("keeps synchronous Pi tool activation ahead of the next startup step without yielding", async () => {
	const order: string[] = [];
	await withToolActivation(
		"pi-start-sync-tools",
		(apply) => {
			apply();
			order.push("activation");
			queueMicrotask(() => order.push("microtask"));
		},
		async ({ emit, readToolRoster }) => {
			const inherit = cloneInheritance.handlePiCloneSessionStart;
			const startup = spyOn(
				cloneInheritance,
				"handlePiCloneSessionStart",
			).mockImplementation((...args) => {
				order.push("clone startup");
				return inherit(...args);
			});
			try {
				await emit("session_start", { reason: "startup" });
				expect(order).toEqual(["activation", "clone startup", "microtask"]);
				expect(readToolRoster()).not.toContain("ctx_memory");
			} finally {
				startup.mockRestore();
			}
		},
	);
});

it("continues session_start and warns once if tool activation rejects", async () => {
	const failure = new Error("host rejected tool activation");
	await withToolActivation(
		"pi-start-rejected-tools",
		() => Promise.reject(failure),
		async ({ db, emit }) => {
			const log = spyOn(logger, "log");
			try {
				await emit("session_start", { reason: "startup" });
				expect(
					getOrCreateSessionMeta(db, "pi-start-rejected-tools").cacheTtl,
				).toBe("1h");
				expect(
					log.mock.calls.filter(([line]) =>
						line.includes("WARN session_start: tool activation"),
					),
				).toEqual([
					[expect.stringContaining("tool activation failed"), failure],
				]);
			} finally {
				log.mockRestore();
			}
		},
	);
});

it("continues session_start and warns once when tool activation never settles", async () => {
	await withToolActivation(
		"pi-start-stalled-tools",
		() => new Promise(() => {}),
		async ({ emit, readToolRoster }) => {
			const log = spyOn(logger, "log");
			jest.useFakeTimers({ doNotFake: ["setImmediate", "performance"] });
			let firstRequestRoster: string | undefined;
			const firstRequest = emit("session_start", { reason: "startup" }).then(
				() => {
					firstRequestRoster = readToolRoster();
				},
			);
			try {
				await afterQueuedImmediates();
				jest.advanceTimersByTime(4_999);
				await afterQueuedImmediates();
				expect(firstRequestRoster).toBeUndefined();
				jest.advanceTimersByTime(1);
				await afterQueuedImmediates();
				expect(firstRequestRoster).toContain("ctx_memory");
				await firstRequest;
				expect(
					log.mock.calls.filter(([line]) =>
						line.includes("WARN session_start: tool activation"),
					),
				).toEqual([
					[
						expect.stringContaining("tool activation timed out after 5000ms"),
						undefined,
					],
				]);
			} finally {
				jest.useRealTimers();
				log.mockRestore();
			}
		},
	);
});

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
		try {
			await run(writer);
		} finally {
			// Closing alone may leave the lock until the connection's statements
			// are collected, and then every later write in this process fails.
			if (writer.inTransaction) writer.exec("ROLLBACK");
		}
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

it.each([
	"session_start",
	"before_agent_start",
] as const)("defers the spawned role when the writer frees after a busy clone copy at %s", (event) => {
	const sessionId = `clone-role-frees-at-${event}`;
	return withClone(sessionId, async ({ db, emit, messages }) => {
		await whileSessionStoreIsBusy(db, async (writer) => {
			const prepare = db.prepare.bind(db);
			const release = mock(() => writer.exec("ROLLBACK"));
			const read = spyOn(db, "prepare").mockImplementation((sql) => {
				const statement = prepare(sql);
				if (sql === "SELECT 1 FROM session_meta WHERE session_id = ?") {
					const get = statement.get.bind(statement);
					statement.get = (...args) => {
						const row = get(...args);
						if (args[0] === sessionId && !release.mock.calls.length) release();
						return row;
					};
				}
				return statement;
			});
			try {
				await emit(event, event === "session_start" ? startEvent : beforeEvent);
				expect(release).toHaveBeenCalledTimes(1);
				expect(cloneSummaries(db, sessionId)).toEqual([]);
				expect(storedRole(db, sessionId)).toEqual({ is_subagent: 0 });
			} finally {
				read.mockRestore();
			}
		});
		if (event === "session_start")
			await emit("before_agent_start", beforeEvent);
		const [prepared] = await emit("context", { messages });
		expect(cloneSummaries(db, sessionId)).toEqual([{ title: inheritedTitle }]);
		expect(storedRole(db, sessionId)).toEqual({ is_subagent: 0 });
		expect(JSON.stringify(prepared)).toContain("<session-history");
	});
});

it.each([
	["session_switch", "new"],
	["session_switch", "resume"],
	["session_switch", "unrecognized"],
	["session_branch", "unrecognized"],
] as const)("does not inherit a parent header after %s(%s)", (event, reason) => {
	const sessionId = `clone-ignored-${event}-${reason}`;
	return withClone(
		sessionId,
		async ({ db, emit, messages, readHeader }) => {
			const log = spyOn(logger, "log");
			try {
				await emit(event, { reason });
				await emit("before_agent_start", beforeEvent);
				await emit("context", { messages });
				expect(readHeader).not.toHaveBeenCalled();
				expect(cloneSummaries(db, sessionId)).toEqual([]);
				expect(cloneTagNumbers(db, sessionId)[0]).toEqual({ tag_number: 1 });
				expect(
					log.mock.calls.filter(([line]) =>
						line.includes("clone-inheritance:"),
					),
				).toEqual([]);
			} finally {
				log.mockRestore();
			}
		},
		"main",
	);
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

it("keeps an existing owed copy when Oh My Pi switches away and resumes it", async () => {
	const sessionId = "clone-busy-switch-back";
	await withClone(sessionId, async ({ db, emit }) => {
		await whileSessionStoreIsBusy(db, async () => {
			await emit("session_start", startEvent);
		});
		getOrCreateSessionMeta(db, sessionId);
		await emit("session_switch", { reason: "new" }, "clone-away");
		await emit("session_switch", { reason: "resume" });
		expect(cloneSummaries(db, sessionId)).toEqual([]);
		await emit("before_agent_start", beforeEvent);
		expect(cloneSummaries(db, sessionId)).toEqual([{ title: inheritedTitle }]);
		await emit("session_shutdown", {}, "clone-away");
	});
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

it("keeps a fresh context-first clone owed before a busy admission refusal writes metadata", async () => {
	const sessionId = "clone-fresh-busy-admission";
	await withClone(sessionId, async ({ db, emit, messages }) => {
		await whileSessionStoreIsBusy(db, async (writer) => {
			const clock = startSqliteRetryClock();
			const acquire = sqlite.withAsyncPrivilegedWriter;
			const endBusyAllowance = mock(() => {
				clock.elapse(PI_CONTEXT_BUDGET.writerMs);
				writer.exec("ROLLBACK");
			});
			const admission = spyOn(
				sqlite,
				"withAsyncPrivilegedWriter",
			).mockImplementation((database, operation, options) =>
				acquire(database, operation, {
					...options,
					beforeRetry(error) {
						endBusyAllowance();
						return options.beforeRetry?.(error);
					},
				}),
			);
			try {
				await expect(emit("context", { messages })).rejects.toMatchObject({
					code: "PI_STORAGE_BUSY",
				});
				expect(endBusyAllowance).toHaveBeenCalledTimes(1);
			} finally {
				admission.mockRestore();
				clock.restore();
			}
		});
		// The refusal queues its store diagnostic on the immediate queue.
		await new Promise<void>((resolve) => setImmediate(resolve));
		expect(
			db
				.prepare(
					"SELECT last_transform_error FROM session_meta WHERE session_id = ?",
				)
				.get(sessionId),
		).toEqual({
			last_transform_error: "SQLite writer acquisition remained busy",
		});
		expect(cloneSummaries(db, sessionId)).toEqual([]);
		const [prepared] = await emit("context", { messages });
		expect(cloneSummaries(db, sessionId)).toEqual([{ title: inheritedTitle }]);
		expect(JSON.stringify(prepared)).toContain("<session-history");
	});
});

it("keeps a clone owed when tag readiness fails after a busy admission BEGIN", async () => {
	const sessionId = "clone-witness-before-tag-readiness-refusal";
	await withClone(sessionId, async ({ db, emit, messages }) => {
		const acquire = sqlite.withAsyncPrivilegedWriter;
		const hydrationFailed = mock(() => {
			throw new PiTagHydrationError(
				"fixture: tag snapshot stopped being ready",
			);
		});
		await whileSessionStoreIsBusy(db, async (writer) => {
			// The clone's metadata check must see the committed snapshot, not the
			// destination row inserted by the connection that still holds the writer.
			writer
				.prepare(
					"INSERT INTO session_meta (session_id, harness) VALUES (?, 'pi')",
				)
				.run(sessionId);
			const admission = spyOn(
				sqlite,
				"withAsyncPrivilegedWriter",
			).mockImplementation((database, operation, options) =>
				acquire(database, operation, {
					...options,
					beforeRetry(error) {
						const ready = spyOn(
							tagSnapshot,
							"isPiTagSnapshotReady",
						).mockImplementation(hydrationFailed);
						try {
							return options.beforeRetry?.(error);
						} finally {
							ready.mockRestore();
						}
					},
				}),
			);
			try {
				await expect(emit("context", { messages })).rejects.toThrow(
					"tag snapshot stopped being ready",
				);
				expect(hydrationFailed).toHaveBeenCalledTimes(1);
				expect(cloneInheritance.piCloneIsOwed(sessionId)).toBe(true);
			} finally {
				admission.mockRestore();
			}
		});
		await afterQueuedImmediates();
		expect(
			db
				.prepare(
					"SELECT last_transform_error FROM session_meta WHERE session_id = ?",
				)
				.get(sessionId),
		).not.toBeNull();
		expect(cloneSummaries(db, sessionId)).toEqual([]);
		await emit("context", { messages });
		expect(cloneSummaries(db, sessionId)).toEqual([{ title: inheritedTitle }]);
	});
});

it("settles a new session before a throwing session_start step", async () => {
	const sessionId = "clone-new-start-throws";
	await withClone(sessionId, async ({ db, emit, readHeader }) => {
		const bind = spyOn(
			staleBuildNotice,
			"bindStaleBuildNotice",
		).mockImplementationOnce(() => {
			throw new Error("fixture: startup aborted before store setup");
		});
		try {
			await expect(emit("session_start", { reason: "new" })).rejects.toThrow(
				"startup aborted before store setup",
			);
			await emit("before_agent_start", beforeEvent);
			expect(readHeader).not.toHaveBeenCalled();
			expect(cloneSummaries(db, sessionId)).toEqual([]);
		} finally {
			bind.mockRestore();
		}
	});
});

it("uses the full destination guard when a busy clone is opened after shutdown", async () => {
	const sessionId = "clone-shutdown-forgets-owed";
	await withClone(sessionId, async ({ db, emit }) => {
		await whileSessionStoreIsBusy(db, async () => {
			await emit("session_start", startEvent);
		});
		await emit("session_shutdown");
		const other = new Database(resolveDatabasePath().dbPath);
		try {
			other
				.prepare(
					"INSERT INTO session_meta (session_id, harness, last_todo_state) VALUES (?, 'pi', 'other-session-todos')",
				)
				.run(sessionId);
		} finally {
			other.close();
		}
		await emit("session_start", startEvent);
		await emit("before_agent_start", beforeEvent);
		expect(cloneSummaries(db, sessionId)).toEqual([]);
		expect(getOrCreateSessionMeta(db, sessionId).lastTodoState).toBe(
			"other-session-todos",
		);
	});
});

it("rechecks an empty clone's parent after a settled lifetime ends", async () => {
	const sessionId = "clone-shutdown-forgets-settled";
	await withClone(sessionId, async ({ db, emit }) => {
		await emit("session_switch", { reason: "new" });
		await emit("session_shutdown");
		await emit("before_agent_start", beforeEvent);
		expect(cloneSummaries(db, sessionId)).toEqual([{ title: inheritedTitle }]);
	});
});

function holdAdmission() {
	const arrived = Promise.withResolvers<void>();
	const release = Promise.withResolvers<void>();
	const acquire = sqlite.withAsyncPrivilegedWriter;
	const admission = spyOn(
		sqlite,
		"withAsyncPrivilegedWriter",
	).mockImplementation(async (database, operation, options) => {
		arrived.resolve();
		await release.promise;
		return acquire(database, operation, options);
	});
	return { arrived, release, admission };
}

function afterQueuedImmediates(): Promise<void> {
	return new Promise((resolve) => setImmediate(resolve));
}

function ompSideEvent(messages: ReturnType<typeof userMessage>[]) {
	return {
		messages: [
			...messages.slice(0, -1),
			{
				role: "developer",
				attribution: "agent",
				content:
					"<system-reminder>\nEphemeral side-channel turn; reuses current conversation context.\nTool catalog attached only to keep prompt cache warm; tools NOT available this turn.\nDo NOT emit tool calls; reply plain text only. Tool calls discarded without execution.\n</system-reminder>",
			},
			{ ...messages.at(-1), attribution: "agent" },
		],
	};
}

async function withOmpSideClone(
	sessionId: string,
	test: Parameters<typeof withSession>[1],
) {
	// An ephemeral pass with no main operation can outlive shutdown even on
	// the stock pass ownership guard. Keep that guard enabled in the fixture.
	__setPiHarnessKindForTesting("omp");
	try {
		await withClone(sessionId, test, "main");
	} finally {
		__setPiHarnessKindForTesting("pi");
	}
}

it("finishes ordinary shutdown and clears context caches while admission is still held", async () => {
	const sessionId = "pi-ordinary-shutdown-during-admission";
	await withSession(sessionId, async ({ emit, messages }) => {
		await emit("session_start", startEvent);
		const { arrived, release, admission } = holdAdmission();
		const clear = spyOn(contextHandler, "clearContextHandlerSession");
		const pass = emit("context", { messages });
		let shutdown: Promise<unknown[]> | undefined;
		try {
			await Promise.race([arrived.promise, pass]);
			shutdown = emit("session_shutdown");
			expect(
				await Promise.race([
					shutdown.then(() => "shutdown"),
					afterQueuedImmediates(),
				]),
			).toBe("shutdown");
			expect(clear.mock.calls).toEqual([[sessionId]]);
		} finally {
			release.resolve();
			await Promise.allSettled([pass, shutdown]);
			clear.mockRestore();
			admission.mockRestore();
		}
	});
});

it("does not start an old copy at writer entry after reopening a metadata-only clone", async () => {
	const sessionId = "clone-shutdown-during-admission";
	await withOmpSideClone(
		sessionId,
		async ({ db, emit, messages, readHeader }) => {
			await whileSessionStoreIsBusy(db, async () => {
				await emit("session_start", startEvent);
			});
			const { arrived, release, admission } = holdAdmission();
			const pass = emit("context", ompSideEvent(messages));
			let shutdown: Promise<unknown[]> | undefined;
			try {
				await Promise.race([arrived.promise, pass]);
				expect(cloneInheritance.piCloneIsOwed(sessionId)).toBe(true);
				shutdown = emit("session_shutdown");
				expect(
					await Promise.race([
						shutdown.then(() => "shutdown"),
						afterQueuedImmediates(),
					]),
				).toBe("shutdown");
				expect(cloneInheritance.piCloneIsOwed(sessionId)).toBe(false);
				db.prepare(
					"INSERT INTO session_meta (session_id, harness, last_todo_state) VALUES (?, 'pi', 'reopened-todos')",
				).run(sessionId);
				await emit("session_start", startEvent);
				expect(cloneSummaries(db, sessionId)).toEqual([]);
				const reopenedHeaderReads = readHeader.mock.calls.length;
				release.resolve();
				await pass;
				expect(cloneSummaries(db, sessionId)).toEqual([]);
				expect(cloneTagNumbers(db, sessionId)).not.toContainEqual({
					tag_number: 37,
				});
				expect(getOrCreateSessionMeta(db, sessionId).lastTodoState).toBe(
					"reopened-todos",
				);
				await emit("before_agent_start", beforeEvent);
				expect(readHeader.mock.calls).toHaveLength(reopenedHeaderReads);
			} finally {
				release.resolve();
				await Promise.allSettled([pass, shutdown]);
				admission.mockRestore();
			}
		},
	);
});

it("keeps the reopened lifetime owed when an old committed copy publishes late", async () => {
	const sessionId = "clone-old-publication-new-owed";
	await withOmpSideClone(sessionId, async ({ db, emit, messages }) => {
		const source = createTestTempDir("pi-clone-source-").dir;
		const previousSessionFile = join(source, "parent.jsonl");
		writeFileSync(
			previousSessionFile,
			`${JSON.stringify({ type: "session", id: cloneParent })}\n`,
		);
		const committed = Promise.withResolvers<void>();
		const release = Promise.withResolvers<void>();
		const acquire = sqlite.withAsyncPrivilegedWriter;
		const admission = spyOn(
			sqlite,
			"withAsyncPrivilegedWriter",
		).mockImplementation(async (database, operation, options) => {
			const meta = await acquire(database, operation, options);
			committed.resolve();
			await release.promise;
			return meta;
		});
		const pass = emit("context", ompSideEvent(messages));
		try {
			await Promise.race([committed.promise, pass]);
			expect(cloneSummaries(db, sessionId)).toEqual([
				{ title: inheritedTitle },
			]);
			await emit("session_shutdown");
			await whileSessionStoreIsBusy(db, async () => {
				await emit("session_branch", { reason: "branch", previousSessionFile });
			});
			expect(cloneInheritance.piCloneIsOwed(sessionId)).toBe(true);
			release.resolve();
			await pass;
			expect(cloneInheritance.piCloneIsOwed(sessionId)).toBe(true);
			await emit("before_agent_start", beforeEvent);
			expect(cloneInheritance.piCloneIsOwed(sessionId)).toBe(false);
		} finally {
			release.resolve();
			await Promise.allSettled([pass]);
			admission.mockRestore();
			cleanupTestTempDir(source);
		}
	});
});

it("does not owe inheritance in a reopened lifetime when the old busy admission rejects", async () => {
	const sessionId = "clone-old-busy-new-unsettled";
	await withOmpSideClone(sessionId, async ({ db, emit, messages }) => {
		const rejected = Promise.withResolvers<void>();
		const release = Promise.withResolvers<void>();
		const acquire = sqlite.withAsyncPrivilegedWriter;
		const clock = startSqliteRetryClock();
		const admission = spyOn(
			sqlite,
			"withAsyncPrivilegedWriter",
		).mockImplementation(async (database, operation, options) => {
			try {
				return await acquire(database, operation, {
					...options,
					beforeRetry(error) {
						clock.elapse(PI_CONTEXT_BUDGET.writerMs);
						return options.beforeRetry?.(error);
					},
				});
			} catch (error) {
				rejected.resolve();
				await release.promise;
				throw error;
			}
		});
		let pass: Promise<unknown[]> | undefined;
		try {
			await whileSessionStoreIsBusy(db, async () => {
				pass = emit("context", ompSideEvent(messages));
				await Promise.race([rejected.promise, pass]);
			});
			await emit("session_shutdown");
			await emit("session_branch", {});
			expect(cloneInheritance.piCloneIsOwed(sessionId)).toBe(false);
			release.resolve();
			await expect(pass).rejects.toMatchObject({ code: "PI_STORAGE_BUSY" });
			expect(cloneInheritance.piCloneIsOwed(sessionId)).toBe(false);
			await afterQueuedImmediates();
			await emit("before_agent_start", beforeEvent);
			expect(cloneSummaries(db, sessionId)).toEqual([]);
		} finally {
			release.resolve();
			await Promise.allSettled([pass]);
			admission.mockRestore();
			clock.restore();
		}
	});
});

it("keeps a reopened new session settled when two old passes release", async () => {
	const sessionId = "clone-new-lifetime-two-old-passes";
	await withClone(
		sessionId,
		async ({ db, emit, messages, readHeader }) => {
			await whileSessionStoreIsBusy(db, async () => {
				await emit("session_start", startEvent);
			});
			const gates = [0, 1].map(() => ({
				arrived: Promise.withResolvers<void>(),
				release: Promise.withResolvers<void>(),
			}));
			const acquire = sqlite.withAsyncPrivilegedWriter;
			let entries = 0;
			const admission = spyOn(
				sqlite,
				"withAsyncPrivilegedWriter",
			).mockImplementation(async (database, operation, options) => {
				const gate = gates[entries++];
				gate?.arrived.resolve();
				await gate?.release.promise;
				return acquire(database, operation, options);
			});
			const passes: Promise<unknown[]>[] = [];
			const launch = async (gate: (typeof gates)[number]) => {
				const pass = emit("context", { messages });
				passes.push(pass);
				await Promise.race([gate.arrived.promise, pass]);
			};
			try {
				await launch(gates[0]);
				await launch(gates[1]);
				await emit("session_shutdown", {}, `${sessionId}-unrelated`);
				expect(cloneInheritance.piCloneIsOwed(sessionId)).toBe(true);
				await emit("session_shutdown");
				await emit("session_start", { reason: "new" });
				const reads = readHeader.mock.calls.length;
				await emit("before_agent_start", beforeEvent);
				expect(readHeader.mock.calls).toHaveLength(reads);
				gates[0].release.resolve();
				await expect(passes[0]).rejects.toBeInstanceOf(
					PiContextSupersededError,
				);
				gates[1].release.resolve();
				await expect(passes[1]).rejects.toBeInstanceOf(
					PiContextSupersededError,
				);
				await emit("before_agent_start", beforeEvent);
				expect(readHeader.mock.calls).toHaveLength(reads);
				expect(cloneInheritance.piCloneIsOwed(sessionId)).toBe(false);
				expect(cloneSummaries(db, sessionId)).toEqual([]);
			} finally {
				for (const gate of gates) gate.release.resolve();
				await Promise.allSettled(passes);
				admission.mockRestore();
			}
		},
		"main",
	);
});

it("does not witness a busy admission when the run was cancelled", async () => {
	const sessionId = "clone-cancelled-busy-admission";
	await withClone(sessionId, async ({ db, emit, messages }) => {
		const acquire = sqlite.withAsyncPrivilegedWriter;
		const controller = new AbortController();
		const rejected = Promise.withResolvers<void>();
		const prepare = spyOn(db, "prepare");
		await whileSessionStoreIsBusy(db, async () => {
			const beforeRetry = mock(() =>
				controller.abort(new Error("user cancelled the fixture turn")),
			);
			const admission = spyOn(
				sqlite,
				"withAsyncPrivilegedWriter",
			).mockImplementation((database, operation, options) =>
				acquire(database, operation, {
					...options,
					beforeRetry(error) {
						beforeRetry();
						return options.beforeRetry?.(error);
					},
				}).finally(rejected.resolve),
			);
			try {
				expect(
					(await emit("context", { messages, signal: controller.signal }))[0],
				).toBeUndefined();
				await rejected.promise;
				expect(beforeRetry).toHaveBeenCalledTimes(1);
				expect(
					prepare.mock.calls.some(
						([sql]) =>
							sql === "SELECT 1 FROM session_meta WHERE session_id = ?",
					),
				).toBe(false);
			} finally {
				admission.mockRestore();
				prepare.mockRestore();
			}
		});
		expect(cloneInheritance.piCloneIsOwed(sessionId)).toBe(false);
		expect(storedRole(db, sessionId)).toBeNull();
	});
});

it("does not witness an ordinary session's refused busy pass", async () => {
	await withSession(
		"pi-ordinary-no-admission-witness",
		async ({ db, emit, messages }) => {
			await emit("session_start", startEvent);
			const clock = startSqliteRetryClock();
			const acquire = sqlite.withAsyncPrivilegedWriter;
			const beforeRetry = mock(() => clock.elapse(PI_CONTEXT_BUDGET.writerMs));
			const prepare = spyOn(db, "prepare");
			const admission = spyOn(
				sqlite,
				"withAsyncPrivilegedWriter",
			).mockImplementation((database, operation, options) =>
				acquire(database, operation, {
					...options,
					beforeRetry(error) {
						beforeRetry();
						return options.beforeRetry?.(error);
					},
				}),
			);
			try {
				await whileSessionStoreIsBusy(db, async () => {
					await expect(emit("context", { messages })).rejects.toMatchObject({
						code: "PI_STORAGE_BUSY",
					});
				});
				expect(beforeRetry).toHaveBeenCalledTimes(1);
				expect(
					prepare.mock.calls.some(
						([sql]) =>
							sql === "SELECT 1 FROM session_meta WHERE session_id = ?",
					),
				).toBe(false);
			} finally {
				prepare.mockRestore();
				admission.mockRestore();
				clock.restore();
			}
		},
	);
});

it("ends the clone lifetime even when its pass throws before writer admission", async () => {
	const sessionId = "clone-failed-before-admission";
	await withClone(sessionId, async ({ db, emit, messages, readHeader }) => {
		await whileSessionStoreIsBusy(db, async () => {
			await emit("session_start", startEvent);
		});
		const prepare = spyOn(
			cloneInheritance,
			"preparePiCloneSession",
		).mockImplementationOnce(() => {
			throw new Error("fixture: preparation failed before admission");
		});
		try {
			await expect(emit("context", { messages })).rejects.toThrow(
				"preparation failed before admission",
			);
			expect(cloneInheritance.piCloneIsOwed(sessionId)).toBe(true);
			await emit("session_shutdown");
			expect(cloneInheritance.piCloneIsOwed(sessionId)).toBe(false);
			const reads = readHeader.mock.calls.length;
			await emit("before_agent_start", beforeEvent);
			expect(readHeader.mock.calls).toHaveLength(reads + 1);
		} finally {
			prepare.mockRestore();
		}
	});
});

it.each([
	"guard read",
	"savepoint writes",
	"COMMIT",
] as const)("owes a fresh clone after a busy admission %s rolls back", (stage) => {
	const sessionId = `clone-fresh-busy-${stage}`;
	return withClone(sessionId, async ({ db, emit, messages }) => {
		const busy = mock(() => {
			throw Object.assign(new Error(`fixture busy ${stage}`), {
				code: "SQLITE_BUSY",
			});
		});
		const prepare = db.prepare.bind(db);
		const exec = db.exec.bind(db);
		const statement = spyOn(db, "prepare").mockImplementation((sql) => {
			if (
				stage === "guard read" &&
				sql ===
					"SELECT COUNT(*) AS count FROM session_meta WHERE session_id = ?"
			)
				busy();
			if (stage === "savepoint writes" && sql.startsWith("INSERT INTO tags")) {
				expect(cloneSummaries(db, sessionId)).toEqual([
					{ title: inheritedTitle },
				]);
				busy();
			}
			return prepare(sql);
		});
		const transaction = spyOn(db, "exec").mockImplementation((sql, ...args) => {
			if (
				stage === "COMMIT" &&
				sql === "COMMIT" &&
				cloneSummaries(db, sessionId).length
			)
				busy();
			return exec(sql, ...args);
		});
		try {
			await expect(emit("context", { messages })).rejects.toMatchObject({
				code: "PI_STORAGE_BUSY",
			});
			expect(busy).toHaveBeenCalledTimes(1);
			expect(cloneSummaries(db, sessionId)).toEqual([]);
			expect(cloneTagNumbers(db, sessionId)).toEqual([]);
		} finally {
			statement.mockRestore();
			transaction.mockRestore();
		}
		await new Promise<void>((resolve) => setImmediate(resolve));
		expect(
			db
				.prepare(
					"SELECT last_transform_error FROM session_meta WHERE session_id = ?",
				)
				.get(sessionId),
		).toEqual({ last_transform_error: `fixture busy ${stage}` });
		await emit("context", { messages });
		expect(cloneSummaries(db, sessionId)).toEqual([{ title: inheritedTitle }]);
	});
});

it("does not owe a copy when the plain metadata witness is also busy", async () => {
	const sessionId = "clone-busy-witness-read";
	await withClone(
		sessionId,
		async ({ db, emit }) => {
			const sql = "SELECT 1 FROM session_meta WHERE session_id = ?";
			const prepare = db.prepare.bind(db);
			const busyWitness = mock(() => {
				throw Object.assign(new Error("fixture busy witness"), {
					code: "SQLITE_BUSY",
				});
			});
			const read = spyOn(db, "prepare").mockImplementation((query) => {
				if (query === sql) busyWitness();
				return prepare(query);
			});
			const log = spyOn(logger, "log");
			try {
				await whileSessionStoreIsBusy(db, async () => {
					await emit("session_start", startEvent);
				});
				read.mockRestore();
				await emit("before_agent_start", beforeEvent);
				expect(busyWitness).toHaveBeenCalledTimes(1);
				expect(cloneSummaries(db, sessionId)).toEqual([]);
				expect(
					log.mock.calls.filter(([line]) =>
						line.includes("clone-inheritance:"),
					),
				).toEqual([
					[expect.stringContaining("run /ctx-wrapup to rebuild, or re-clone")],
				]);
			} finally {
				read.mockRestore();
				log.mockRestore();
			}
		},
		"main",
	);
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
				`[magic-context][pi] clone-inheritance: skipped source=${cloneParent} dest=${sessionId} because the store was busy and the session already has its own state`,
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
