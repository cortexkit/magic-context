import { openTestDb } from "../../src/test-db";
import { expect, test } from "bun:test";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import {
	closeDatabase,
	getPersistedSchemaVersion,
	LATEST_SUPPORTED_VERSION,
	openDatabase,
} from "../../../plugin/src/features/magic-context/storage-db";
import { inspectLivePiProcesses } from "../../../plugin/src/shared/rpc-utils";
import { Database as ContextDatabase } from "../../../plugin/src/shared/sqlite";
import { STORAGE_NOTICE_PREFIX } from "../../../plugin/src/v2/hooks/storage-notice";
import {
	isolation,
	spawnOpencode2,
	waitForPluginActive,
} from "../../src/opencode2-runner/spawn";
import {
	idleAfter,
	observeStorage,
	startStorageMigrationBlocker,
	storageWatchdog,
	waitForManagedStorageTurn,
	waitForStoragePhase,
} from "./storage-observations.fixture";

// A shared context.db one schema version behind this build, with a live process
// advertising itself as an OpenCode server of an older build (a discovery file,
// the way an OpenCode 1 server with an older plugin appears). The OpenCode 2 host
// must refuse the migration and the turn, and say why: in the Magic Context log
// with the blocking PID, and in the conversation. Once the blocker is gone, the
// next turn must migrate and get a reply from the same host process.
test("OpenCode 2 names a migration refused by an older live host, then recovers without a restart", async () => {
	// The guard also treats every live Pi harness on this machine as a possible
	// holder of the default shared database, and the host sees this store as that
	// database. A live Pi here would keep blocking after the fake blocker exits.
	const pi = inspectLivePiProcesses();
	if (pi.processIds.length > 0)
		throw new Error(
			`a live Pi harness (PID ${pi.processIds.join(", ")}) would block the migration this test expects to succeed; stop it and rerun`,
		);

	const fixture = isolation();
	const logPath = join(fixture.root, "magic-context.log");
	fixture.env.MAGIC_CONTEXT_LOG_PATH = logPath;
	const storageDir = fixture.env.MAGIC_CONTEXT_STORAGE_DIR!;
	const dbPath = join(storageDir, "context.db");
	mkdirSync(storageDir, { recursive: true });
	// Current schema, then the newest upstream migration removed, so the host has
	// one migration to run on open.
	openDatabase(dbPath);
	closeDatabase();
	const seeded = new ContextDatabase(dbPath);
	seeded.exec("PRAGMA busy_timeout = 5000");
	seeded
		.prepare("DELETE FROM schema_migrations WHERE version = ?")
		.run(LATEST_SUPPORTED_VERSION);
	seeded.exec("DROP TABLE single_store_state");
	seeded.close();
	const persistedVersion = () => {
		const db = new ContextDatabase(dbPath);
		try {
			db.exec("PRAGMA busy_timeout = 5000");
			return getPersistedSchemaVersion(db);
		} finally {
			db.close();
		}
	};
	expect(persistedVersion()).toBe(LATEST_SUPPORTED_VERSION - 1);

	const blocker = startStorageMigrationBlocker(fixture.env);
	const blockerDir = join(storageDir, "rpc", "older-opencode-host");
	mkdirSync(blockerDir, { recursive: true });
	writeFileSync(
		join(blockerDir, `port-${blocker.pid}.json`),
		JSON.stringify({
			port: 1,
			pid: blocker.pid,
			started_at: Date.now() + 1_000,
			kind: "OpenCode server",
			instance_id: "older-opencode-host",
		}),
	);

	const host = await spawnOpencode2({
		existingIsolation: fixture,
		prepareContextDatabase: false,
		magicContextConfig: {
			execute_threshold_tokens: { default: 20_000 },
			historian: { two_pass: false },
			dreamer: { disable: true },
			memory: { enabled: false },
		},
	}).catch(async (error: unknown) => {
		blocker.kill();
		await blocker.exited;
		throw error;
	});
	const log = () => (existsSync(logPath) ? readFileSync(logPath, "utf8") : "");
	// The plugin logger flushes in batches, so a line can trail the turn that wrote it.
	const logOnceContains = (text: string) => waitForStoragePhase(host, `plugin log line ${text}`, () => {
		const content = log();
		return content.includes(text) ? content : undefined;
	});
	try {
		const client = OpenCode.make({
			baseUrl: host.url,
			headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
		});
		const session = await client.session.create({
			title: "storage refusal reason",
			location: { directory: host.cwd },
			model: { providerID: "openai", id: "mock-model" },
		});
		await waitForPluginActive(client, host.cwd);
		let historianCalls = 0;
		const rows = () => {
			const db = openTestDb(
				join(fixture.env.XDG_DATA_HOME!, "opencode", fixture.env.OPENCODE_DB!),
				{
					readonly: true,
				},
			);
			try {
				// Newer OpenCode hosts may store assistant text outside the message row.
				const parts = db.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session_part'").get()
					? db.prepare("SELECT data FROM session_part WHERE message_id = ? ORDER BY ordinal")
					: undefined;
				const messages = db.prepare("SELECT id, type, data FROM session_message WHERE session_id = ? ORDER BY seq")
					.all(session.id) as Array<{ id: string; type: string; data: string }>;
				return messages.map((row) => {
					const data = JSON.parse(row.data) as Record<string, unknown>;
					if (parts && row.type === "assistant" && Array.isArray(data.content) && data.content.length === 0) {
						data.content = (parts.all(row.id) as Array<{ data: string }>).map((part) => JSON.parse(part.data));
					}
					return { id: row.id, type: row.type, data };
				});
			} finally {
				db.close();
			}
		};
		const promptAndWait = async (text: string, signal: AbortSignal) => {
			const prompt = await client.session.prompt({ sessionID: session.id, text }, { signal });
			return observeStorage(signal, () => idleAfter(rows(), prompt.id));
		};
		const turn = (text: string) => storageWatchdog(host, `terminal row for ${text.split(" ")[0]}`, (signal) =>
			promptAndWait(text, signal));
		const noticeRows = () => rows().filter(
			(row) => row.type === "synthetic" && String(row.data.text).startsWith(STORAGE_NOTICE_PREFIX),
		);

		const beforeBlocked = host.mock.requests().length;
		expect((await turn("TURN-WHILE-BLOCKED")).data.outcome).toBe("interrupted");
		expect(persistedVersion()).toBe(LATEST_SUPPORTED_VERSION - 1);
		const refusedLog = await logOnceContains("arm=storage-unavailable");
		expect(refusedLog).toContain(`OpenCode server (PID ${blocker.pid})`);
		expect(refusedLog).toContain(
			`The database is at upstream migration v${LATEST_SUPPORTED_VERSION - 1}; this build needs v${LATEST_SUPPORTED_VERSION}.`,
		);
		expect(refusedLog).toContain("arm=storage-unavailable");
		// The notice is stored once the refused turn has ended, not during it.
		const refusal = await waitForStoragePhase(host, "persisted storage refusal notice", () => noticeRows()[0]);
		expect(refusal).toMatchObject({
			type: "synthetic",
			data: expect.objectContaining({
				text: expect.stringContaining(`OpenCode server (PID ${blocker.pid})`),
			}),
		});
		// Storing the notice starts a turn of its own on this host; that turn ends
		// before the provider instead of asking the model to answer the notice.
		const refusalIdle = await waitForStoragePhase(host, "terminal row after the storage refusal notice", () => idleAfter(rows(), refusal.id));
		expect(refusalIdle.data.outcome).toBe("interrupted");
		await logOnceContains("arm=storage-notice-turn");
		expect(host.mock.requests().slice(beforeBlocked)).toEqual([]);

		blocker.kill();
		await blocker.exited;
		host.mock.setDefault({
			text: "REPLY-AFTER-RECOVERY",
			usage: { input_tokens: 100, output_tokens: 10 },
		});

		await waitForManagedStorageTurn(host, "first managed request after the older host exited", async (signal) => {
			const idle = await promptAndWait("TURN-AFTER-BLOCKER-STOPPED", signal);
			const attempts = host.mock.requests().slice(beforeBlocked);
			if (idle.data.outcome === "interrupted" && attempts.length === 0) return false;
			expect(idle.data.outcome).toBe("succeeded");
			expect(attempts).toHaveLength(1);
			expect(attempts[0]?.rawBody).toContain("TURN-AFTER-BLOCKER-STOPPED");
			expect(attempts[0]?.rawBody).toContain("<session-history>");
			return true;
		});
		expect(persistedVersion()).toBe(LATEST_SUPPORTED_VERSION);
		const recoveredLog = await logOnceContains("v2 storage recovered");
		expect(recoveredLog).toContain(
			"The historian and dreamer are running again.",
		);
		expect(recoveredLog).toContain(
			"Restart OpenCode to enable Magic Context's tools.",
		);
		expect(JSON.stringify(rows())).toContain("REPLY-AFTER-RECOVERY");
		const recovery = await waitForStoragePhase(host, "persisted storage recovery notice", () => noticeRows()[1]);
		await waitForStoragePhase(host, "terminal row after the storage recovery notice", () => idleAfter(rows(), recovery.id));
		// One refusal notice and one recovery notice, both kept in the conversation.
		expect(noticeRows()).toHaveLength(2);

		// A priced pass (over the execute threshold) and the defer pass after it,
		// with both notices in the transcript. The notices are never served, and the
		// defer pass sends the priced pass's bytes unchanged as its prefix.
		host.mock.addMatcher((body) => {
			const range = JSON.stringify(body).match(/Messages (\d+)-(\d+):/);
			if (!range) return null;
			historianCalls++;
			return {
				text: `<compartment start="${range[1]}" end="${range[2]}" title="Recovered history"><p1>The turns after recovery record durable history.</p1></compartment>`,
				usage: { input_tokens: 100, output_tokens: 40 },
			};
		});
		host.mock.setDefault({
			text: "pressure reply",
			usage: { input_tokens: 30_000, output_tokens: 10 },
		});
		await turn(`PRESSURE-TURN ${"recovered history ".repeat(60)}`);
		host.mock.setDefault({
			text: "priced reply",
			usage: { input_tokens: 1_000, output_tokens: 10 },
		});
		await turn(`PRICED-TURN ${"recovered history ".repeat(60)}`);
		host.mock.setDefault({
			text: "defer reply",
			usage: { input_tokens: 1_000, output_tokens: 10 },
		});
		await turn(`DEFER-TURN ${"recovered history ".repeat(60)}`);

		const decisions = await logOnceContains("inputTokens=1000 ");
		const schedulerLine = (inputTokens: number) =>
			decisions
				.split("\n")
				.find(
					(line) =>
						line.includes(`[${session.id}]`) &&
						line.includes("transform scheduler:") &&
						line.includes(`inputTokens=${inputTokens} `),
				);
		expect(schedulerLine(30_000)).toContain("decision=execute");
		expect(schedulerLine(1_000)).toContain("decision=defer");
		const served = (marker: string) => {
			const matching = host.mock.requests().filter((request) => {
				const text = JSON.stringify(request.body);
				const input = (request.body as { input?: unknown[] }).input ?? [];
				return (
					!/Messages \d+-\d+:/.test(text) &&
					JSON.stringify(input.at(-1) ?? null).includes(marker)
				);
			});
			const request = matching.at(-1);
			if (!request) throw new Error(`no served request for ${marker}`);
			return request.body as { input: unknown[]; instructions?: unknown };
		};
		const priced = served("PRICED-TURN");
		const deferred = served("DEFER-TURN");
		expect(deferred.instructions).toEqual(priced.instructions);
		expect(deferred.input.slice(0, priced.input.length)).toEqual(priced.input);
		for (const request of host.mock.requests())
			expect(JSON.stringify(request.body)).not.toContain(STORAGE_NOTICE_PREFIX);
		// Still exactly two notices: the recovery notice is delivered once.
		expect(noticeRows()).toHaveLength(2);

		// The historian runs after recovery without a restart.
		const compartments = () => {
			const db = new ContextDatabase(dbPath);
			try {
				db.exec("PRAGMA busy_timeout = 5000");
				return (
					db
						.prepare(
							"SELECT COUNT(*) AS count FROM compartments WHERE session_id = ?",
						)
						.get(session.id) as { count: number }
				).count;
			} finally {
				db.close();
			}
		};
		await client.session.command({
			sessionID: session.id,
			name: "ctx-wrapup",
			text: "2",
		});
		await waitForStoragePhase(host, "historian publication after storage recovery", () => compartments() || undefined);
		expect(historianCalls).toBeGreaterThan(0);
		expect(compartments()).toBeGreaterThan(0);
	} finally {
		blocker.kill();
		await blocker.exited;
		await host.stop();
	}
}, 360_000);
