import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import {
	appendFileSync,
	mkdirSync,
	rmSync,
	utimesSync,
	writeFileSync,
} from "node:fs";
import * as fsPromises from "node:fs/promises";
import * as os from "node:os";
import { join, relative } from "node:path";
import { pathToFileURL } from "node:url";
import { DreamerConfigSchema } from "@magic-context/core/config/schema/magic-context";
import { readRetrospectiveScanWindow } from "@magic-context/core/features/magic-context/dreamer/retrospective-raw-provider";
import { runMigrations } from "@magic-context/core/features/magic-context/migrations";
import {
	advanceSessionActivity,
	readSessionActivity,
} from "@magic-context/core/features/magic-context/session-activity";
import { runSessionProjectBackfill } from "@magic-context/core/features/magic-context/session-project-backfill";
import { initializeDatabase } from "@magic-context/core/features/magic-context/storage-db";
import { updateSessionMeta } from "@magic-context/core/features/magic-context/storage-meta-session";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import * as logger from "@magic-context/core/shared/logger";
import { Database } from "@magic-context/core/shared/sqlite";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import { __test, registerPiDreamerProject, runPiDreamForProject } from ".";
import {
	clearCachedModule,
	defaultLoaders,
	loadDefaultPiSessionApi,
} from "./pi-session-api";
import { createPiPrimerRawProviderFactory } from "./primer-raw-provider-pi";
import { PiRetrospectiveRawProvider } from "./retrospective-raw-provider-pi";
import { backfillPiSessionActivity } from "./session-activity-pi";

const originalLoaders = [...defaultLoaders];
const envKeys = ["PI_CODING_AGENT_DIR", "PI_CODING_AGENT_SESSION_DIR"] as const;
const originalEnv = envKeys.map((key) => [key, process.env[key]] as const);
const id = "01a1e194-eb86-77aa-89d4-f56d078d4701";
const createdAt = 1_700_000_000_000;
let home: string;
let project: string;
let homedirSpy: ReturnType<typeof spyOn<typeof os, "homedir">>;

beforeEach(() => {
	home = createTestTempDir("mc-pi-session-files-").dir;
	project = join(home, "project");
	mkdirSync(project);
	homedirSpy = spyOn(os, "homedir").mockReturnValue(home);
	delete process.env.PI_CODING_AGENT_DIR;
	delete process.env.PI_CODING_AGENT_SESSION_DIR;
	setHarness("pi");
	clearCachedModule();
	defaultLoaders.splice(
		0,
		defaultLoaders.length,
		...originalLoaders.map(({ name }) => ({
			name,
			load: async () => {
				throw new Error("SDK is not on disk");
			},
		})),
	);
});

afterEach(() => {
	__test.reset();
	homedirSpy.mockRestore();
	clearCachedModule();
	defaultLoaders.splice(0, defaultLoaders.length, ...originalLoaders);
	for (const [key, value] of originalEnv) {
		if (value === undefined) delete process.env[key];
		else process.env[key] = value;
	}
	_resetHarnessForTesting();
	rmSync(home, { recursive: true, force: true });
});

function writeSession(
	agentDir: string,
	cwd = project,
	sessionId = id,
	start = createdAt,
) {
	return writeSessionInDirectory(
		join(
			agentDir,
			"sessions",
			`--${cwd.replace(/^\//, "").replaceAll("/", "-")}--`,
		),
		cwd,
		sessionId,
		start,
	);
}

function writeSessionInDirectory(
	dir: string,
	cwd = project,
	sessionId = id,
	start = createdAt,
	feedback = "please correct that",
) {
	const timestamp = new Date(start).toISOString();
	mkdirSync(dir, { recursive: true });
	const path = join(
		dir,
		`${timestamp.replace(/[:.]/g, "-")}_${sessionId}.jsonl`,
	);
	const entries = [
		{ type: "session", version: 3, id: sessionId, timestamp, cwd },
		...(
			[
				["user", "first request"],
				["assistant", "reply"],
				["user", feedback],
			] as const
		).map(([role, text], index) => ({
			type: "message",
			id: `0000000${index + 1}`,
			parentId: index ? `0000000${index}` : null,
			timestamp: new Date(start + index + 1).toISOString(),
			message: {
				role,
				content: [{ type: "text", text }],
				timestamp: start + index + 1,
			},
		})),
	];
	writeFileSync(
		path,
		`${entries.map((entry) => JSON.stringify(entry)).join("\n")}\n`,
	);
	return { path, entries };
}

function createDatabase(): Database {
	const db = new Database(":memory:");
	initializeDatabase(db);
	runMigrations(db);
	return db;
}

test("Pi retrospective scans matching nested sessions and advances its scan without the SDK", async () => {
	const agentDir = join(home, ".pi", "agent");
	writeSession(agentDir);
	const other = "01a1e194-eb86-77aa-89d4-f56d078d4702";
	writeSession(agentDir, join(home, "another-project"), other, createdAt + 100);
	const db = createDatabase();
	try {
		advanceSessionActivity(db, id, createdAt + 3);
		advanceSessionActivity(db, other, createdAt + 103);
		const flat = new PiRetrospectiveRawProvider({
			projectCwd: project,
			contextDb: db,
			sessionDir: join(agentDir, "sessions"),
		});
		// An explicit directory is flat, so passing the root as if it were a
		// project's folder would report no work without advancing the scan.
		expect(
			await readRetrospectiveScanWindow(flat, "project", createdAt, createdAt),
		).toMatchObject({
			messages: [],
			maxScannedTs: createdAt,
		});
		const provider = new PiRetrospectiveRawProvider({
			projectCwd: project,
			contextDb: db,
		});
		const result = await readRetrospectiveScanWindow(
			provider,
			"project",
			createdAt,
			createdAt,
		);
		expect(
			result.messages.map(({ sessionId, text, followsAssistantReply }) => ({
				sessionId,
				text,
				followsAssistantReply,
			})),
		).toEqual([
			{
				sessionId: id,
				text: "first request",
				followsAssistantReply: undefined,
			},
			{
				sessionId: id,
				text: "please correct that",
				followsAssistantReply: true,
			},
		]);
		expect(result.maxScannedTs).toBe(createdAt + 3);
	} finally {
		db.close();
	}
});

test("Pi primer history reads a nested session without the SDK", async () => {
	writeSession(join(home, ".pi", "agent"));
	const provider = await createPiPrimerRawProviderFactory()(id);
	expect(provider?.readMessagePage?.(0, 1, 1)[0]?.parts).toEqual([
		{ type: "text", text: "first request" },
	]);
});

test("Pi uses native nested history when its SDK is available and there is no override", async () => {
	const agentDir = join(home, "native-agent");
	const { path } = writeSession(agentDir);
	defaultLoaders.unshift({
		name: "fixture SDK",
		load: async () => ({ getAgentDir: () => agentDir }),
	});
	const provider = new PiRetrospectiveRawProvider({ projectCwd: project });
	expect(await provider.listProjectSessions("project")).toMatchObject([
		{ path },
	]);
});

test.each([
	true,
	false,
])("Pi scans only the explicit flat root with SDK available: %s", async (withSdk) => {
	const agentDir = join(home, "agent");
	process.env.PI_CODING_AGENT_DIR = agentDir;
	if (withSdk) {
		defaultLoaders.unshift({
			name: "fixture SDK",
			load: async () => ({ getAgentDir: () => agentDir }),
		});
	}
	const custom = join(home, "flat");
	process.env.PI_CODING_AGENT_SESSION_DIR = custom;
	writeSession(agentDir);
	const { path } = writeSessionInDirectory(
		custom,
		project,
		id,
		createdAt,
		"custom feedback",
	);
	writeSessionInDirectory(custom, join(home, "foreign"), "foreign-id");
	const provider = new PiRetrospectiveRawProvider({ projectCwd: project });
	expect(await provider.listProjectSessions("project")).toMatchObject([
		{ path },
	]);
	expect(
		(await provider.readUserMessagesSince(id, createdAt, 10)).messages.at(-1),
	).toMatchObject({
		text: "custom feedback",
		followsAssistantReply: true,
	});
});

test("Pi ignores nested history when the explicit directory is missing and reports it once", async () => {
	writeSession(join(home, ".pi", "agent"));
	process.env.PI_CODING_AGENT_SESSION_DIR = join(home, "missing");
	const log = spyOn(logger, "log");
	try {
		const provider = new PiRetrospectiveRawProvider({ projectCwd: project });
		const first = await provider.listProjectSessions("project");
		const second = await provider.listProjectSessions("project");
		const primer = await createPiPrimerRawProviderFactory()(id);
		expect([first, second, primer]).toEqual([[], [], null]);
		const diagnostics = log.mock.calls.filter(([message]) =>
			message.includes("explicit Pi session directory"),
		);
		expect(diagnostics).toHaveLength(1);
		expect(JSON.stringify(diagnostics)).not.toContain(home);
	} finally {
		log.mockRestore();
	}
});

test("Pi primer lookup reads a custom-only session and not the native copy of a colliding ID", async () => {
	const custom = join(home, "flat");
	process.env.PI_CODING_AGENT_SESSION_DIR = custom;
	writeSession(join(home, ".pi", "agent"));
	for (const sessionId of [id, "custom-only"]) {
		writeSessionInDirectory(
			custom,
			project,
			sessionId,
			createdAt,
			"custom primer source",
		);
	}
	for (const sessionId of ["custom-only", id]) {
		const provider = await createPiPrimerRawProviderFactory()(sessionId);
		expect(provider?.readMessagePage?.(0, 3, 3).at(-1)?.parts).toEqual([
			{ type: "text", text: "custom primer source" },
		]);
	}
});

test("Pi retrospective excludes registered helpers even with recent activity", async () => {
	const custom = join(home, "flat");
	const { path } = writeSessionInDirectory(custom);
	writeSessionInDirectory(custom, project, "helper-id");
	const db = createDatabase();
	try {
		updateSessionMeta(db, "helper-id", { isSubagent: true });
		advanceSessionActivity(db, "helper-id", createdAt + 3);
		advanceSessionActivity(db, id, createdAt + 3);
		const provider = new PiRetrospectiveRawProvider({
			projectCwd: project,
			contextDb: db,
			sessionDir: custom,
		});
		expect(await provider.listProjectSessions("project")).toMatchObject([
			{ path },
		]);
	} finally {
		db.close();
	}
});

test("Pi scheduled and manual dreamers both read the host's custom root instead of the environment root", async () => {
	const start = Date.now() - 1000;
	const custom = join(home, "host-flat");
	const { path } = writeSessionInDirectory(
		custom,
		project,
		id,
		start,
		"feedback from host directory",
	);
	process.env.PI_CODING_AGENT_SESSION_DIR = join(home, "env-flat");
	writeSessionInDirectory(
		process.env.PI_CODING_AGENT_SESSION_DIR,
		project,
		id,
		start,
		"feedback from environment directory",
	);
	const db = createDatabase();
	const owner = {};
	const projectIdentity = "git:pi-explicit-history";
	const prompts: string[] = [];
	let registration:
		| Parameters<
				Parameters<typeof __test.setStartDreamScheduleTimerFactory>[0]
		  >[0]
		| undefined;
	__test.setStartDreamScheduleTimerFactory(async (opts) => {
		registration = opts;
		return () => {};
	});
	__test.setPiSubagentRunnerFactory(
		() =>
			({
				run: async ({ userMessage }: { userMessage: string }) => {
					prompts.push(userMessage);
					return { ok: true, assistantText: "n", cost: 0, durationMs: 1 };
				},
			}) as never,
	);
	try {
		advanceSessionActivity(db, id, start + 3);
		registerPiDreamerProject({
			db,
			projectDir: project,
			projectIdentity,
			registrationOwner: owner,
			config: DreamerConfigSchema.parse({ pi: { model: "test/model" } }),
			harness: "pi",
			embeddingConfig: { provider: "off" },
			memoryEnabled: true,
			gitCommitIndexing: { enabled: false, since_days: 30, max_commits: 1 },
			sessionDir: custom,
		});
		const scheduled = await registration
			?.retrospectiveRawProvider?.()
			?.listProjectSessions(projectIdentity);
		const primer = await registration?.primerRawProviderFactory?.(id);
		await runPiDreamForProject(projectIdentity, "retrospective", owner);
		expect(scheduled).toMatchObject([{ path }]);
		expect(primer?.readMessagePage?.(0, 3, 3).at(-1)?.parts).toEqual([
			{ type: "text", text: "feedback from host directory" },
		]);
		expect(prompts).toHaveLength(1);
		expect(prompts[0]).toContain("feedback from host directory");
		expect(prompts[0]).not.toContain("feedback from environment directory");
	} finally {
		db.close();
	}
});

test("Pi project backfill finishes and seeds message activity without the SDK", async () => {
	const { path, entries } = writeSession(join(home, ".pi", "agent"));
	const db = createDatabase();
	try {
		const source = async () => {
			const api = await loadDefaultPiSessionApi();
			const sessions = (await api.listSessions()) as {
				id: string;
				cwd: string;
				path: string;
			}[];
			return sessions.map((session) => ({
				sessionId: session.id,
				directory: session.cwd,
			}));
		};
		const options = {
			now: () => createdAt,
			resolveIdentity: () => "test-project",
		};
		await expect(
			runSessionProjectBackfill(
				db,
				async () => {
					throw new Error("SDK was previously unavailable");
				},
				options,
			),
		).rejects.toThrow("previously unavailable");
		const state = () =>
			db
				.prepare(
					"SELECT status, lease_expires_at FROM session_project_backfill_state WHERE harness = 'pi'",
				)
				.get();
		expect(state()).toEqual({ status: "running", lease_expires_at: createdAt });
		expect(await runSessionProjectBackfill(db, source, options)).toMatchObject({
			status: "completed",
			backfilledSessions: 1,
		});
		expect(state()).toEqual({ status: "completed", lease_expires_at: null });
		const api = await loadDefaultPiSessionApi();
		const sessions = (await api.listSessions()) as {
			id: string;
			path: string;
		}[];
		expect(sessions.map((session) => session.path)).toEqual([path]);
		expect(await api.loadEntriesFromFile(path)).toEqual(entries);
		await backfillPiSessionActivity(
			db,
			"pi",
			new Map(sessions.map((session) => [session.id, session.path])),
		);
		expect(readSessionActivity(db, id)).toBe(createdAt + 3);
	} finally {
		db.close();
	}
});

test.each([
	["absolute path", (dir: string) => dir],
	["relative path", (dir: string) => relative(process.cwd(), dir)],
	["tilde path", () => "~/custom folder "],
	["file URL", (dir: string) => pathToFileURL(dir).href],
])("Pi finds the same custom agent folder from a configured %s as its SDK", async (form, configured) => {
	const dir = join(home, "custom folder ");
	const { path } = writeSession(dir);
	process.env.PI_CODING_AGENT_DIR = configured(dir);
	const host = await import("@earendil-works/pi-coding-agent");
	expect(host.getAgentDir()).toBe(
		form === "relative path" ? configured(dir) : dir,
	);
	const api = await loadDefaultPiSessionApi();
	const sdkSessions = await host.SessionManager.listAll();
	const expectedPath =
		form === "relative path" ? relative(process.cwd(), path) : path;
	expect(sdkSessions).toMatchObject([{ id, cwd: project, path: expectedPath }]);
	expect(await api.listSessions()).toMatchObject([
		{ id, cwd: project, path: expectedPath },
	]);
});

test("Pi file and SDK listings have the same order, paths and parsed entries", async () => {
	const agentDir = join(home, ".pi", "agent");
	const first = writeSession(agentDir, project, id, createdAt + 100);
	const second = writeSession(
		agentDir,
		join(home, "another-project"),
		"01a1e194-eb86-77aa-89d4-f56d078d4702",
	);
	appendFileSync(second.path, "not JSON\n\n");
	utimesSync(first.path, 1, 1);
	utimesSync(second.path, 2, 2);
	const custom = writeSession(join(home, "not-the-agent-dir"));
	process.env.PI_CODING_AGENT_SESSION_DIR = join(custom.path, "..");
	writeFileSync(
		join(agentDir, "sessions", "not-in-a-project-directory.jsonl"),
		`${JSON.stringify(first.entries[0])}\n`,
	);
	const fields = (sessions: unknown[]) =>
		(sessions as { id: string; cwd: string; path: string }[]).map(
			({ id, cwd, path }) => ({
				id,
				cwd,
				path,
			}),
		);
	const files = await loadDefaultPiSessionApi();
	expect(
		fields(await files.listSessions()).map((session) => session.path),
	).toEqual([first.path, second.path]);
	for (const load of [
		() => import("@earendil-works/pi-coding-agent"),
		() => import("pi-coding-agent-087"),
		() => import("pi-coding-agent-130"),
	]) {
		const host = await load();
		expect(host.getAgentDir()).toBe(agentDir);
		clearCachedModule();
		const sdk = await loadDefaultPiSessionApi([
			{ name: "installed Pi SDK", load: async () => host },
		]);
		expect(fields(await files.listSessions())).toEqual(
			fields(await sdk.listSessions()),
		);
		for (const { path, entries } of [first, second]) {
			expect(await sdk.loadEntriesFromFile(path)).toEqual(entries);
			expect(await files.loadEntriesFromFile(path)).toEqual(entries);
		}
	}
});

test("Pi treats a missing history root as empty and logs it once without a home path", async () => {
	const log = spyOn(logger, "log");
	try {
		const provider = new PiRetrospectiveRawProvider({ projectCwd: project });
		expect(await provider.listProjectSessions("project")).toEqual([]);
		const messages = log.mock.calls
			.map(([message]) => message)
			.filter((message) => message.includes("Pi history folder"));
		expect(messages).toHaveLength(1);
		expect(messages[0]).toContain("sessions");
		expect(messages[0]).not.toContain(home);
	} finally {
		log.mockRestore();
	}
});

test("Pi distinguishes an unreadable history root from no sessions", async () => {
	const historyRoot = join(home, ".pi", "agent", "sessions");
	mkdirSync(historyRoot, { recursive: true });
	// Inject the permission failure so the same test works even as root.
	const read = spyOn(fsPromises, "readdir").mockRejectedValueOnce(
		Object.assign(new Error(`Permission denied: ${historyRoot}`), {
			code: "EACCES",
		}),
	);
	const log = spyOn(logger, "log");
	try {
		const provider = new PiRetrospectiveRawProvider({ projectCwd: project });
		await expect(provider.listProjectSessions("project")).rejects.toThrow(
			/Pi history folder.*EACCES/,
		);
		expect(read).toHaveBeenCalledWith(historyRoot, { withFileTypes: true });
		const diagnostics = log.mock.calls.filter(([message]) =>
			message.includes("Pi history folder"),
		);
		expect(diagnostics).toHaveLength(1);
		expect(diagnostics[0]?.[1]).toEqual({ code: "EACCES" });
		expect(JSON.stringify(diagnostics)).not.toContain(home);
	} finally {
		read.mockRestore();
		log.mockRestore();
	}
});
