import { expect, it } from "bun:test";
import { createHash } from "node:crypto";
import { rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
	freezePiContentDecision,
	getPiContentDecisions,
} from "@magic-context/core/features/magic-context/pi-content-decisions";
import {
	getPendingOps,
	insertTag,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import { getNativeReplayState } from "@magic-context/core/features/magic-context/storage-native-replay";
import { createTagger } from "@magic-context/core/features/magic-context/tagger";
import { applyPendingOperations } from "@magic-context/core/hooks/magic-context/apply-operations";
import { Database } from "@magic-context/core/shared/sqlite";
import { tagTranscript } from "@magic-context/core/shared/tag-transcript";
import {
	clearSessionMetaFixtureFault,
	rejectSessionMetaCollectionWrites,
} from "../../plugin/src/features/magic-context/__tests__/session-meta-faults";
import { startGatedSqliteWriteLocker } from "../../plugin/src/shared/sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import { authorizePiToolRemoval } from "./native-replay-state-pi";
import {
	assistantToolCall,
	createTestDb,
	toolResultMessage,
} from "./test-utils.test";
import { createPiTranscript } from "./transcript-pi";

async function nodeWitnessStep<T>(
	step: string,
	pending: PromiseLike<T>,
): Promise<T> {
	let timer: ReturnType<typeof setTimeout> | undefined;
	const deadline = new Promise<never>((_, reject) => {
		timer = setTimeout(
			() =>
				reject(
					new Error(
						`Node admission witness timed out after 5000ms while ${step}`,
					),
				),
			5000,
		);
	});
	try {
		return await Promise.race([pending, deadline]);
	} finally {
		clearTimeout(timer);
	}
}

it("Pi write admission preserves the last served array under contention and retries reclaim", () => {
	const dir = createTestTempDirFromPath(join(tmpdir(), "pi-write-admission-"));
	const path = join(dir, "context.db");
	const db = createTestDb(path);
	const blocker = new Database(path);
	const sessionId = "pi-write-admission";
	try {
		const messages = Array.from({ length: 22 }, (_, index) => [
			assistantToolCall(
				`call-${index}`,
				"read",
				{ path: `${index}` },
				index * 2,
			),
			toolResultMessage(`call-${index}`, "result ".repeat(100), index * 2 + 1),
		]).flat();
		const tagger = createTagger();
		tagger.initFromDb(sessionId, db);
		let removalAttempts = 0;
		const prepare = () => {
			const saved = getNativeReplayState(db, sessionId).toolInputs;
			const transcript = createPiTranscript(
				structuredClone(messages),
				sessionId,
				messages.map((_, index) => `entry-${index}`),
				{
					authorizeToolRemoval: (callId) => {
						removalAttempts++;
						return authorizePiToolRemoval({
							db,
							sessionId,
							callId,
							saved,
							canApply: true,
						});
					},
				},
			);
			const { targets } = tagTranscript(sessionId, transcript, tagger, db);
			return { transcript, targets };
		};
		const first = prepare();
		first.transcript.commit();
		const hash = (transcript: ReturnType<typeof createPiTranscript>) =>
			createHash("sha256")
				.update(JSON.stringify(transcript.getOutputMessages()))
				.digest("hex");
		const lastGoodHash = hash(first.transcript);
		const { transcript, targets } = prepare();
		const tag = [...targets.keys()][0];
		if (tag === undefined) throw new Error("Expected a reclaim target");
		queuePendingOp(db, sessionId, tag, "drop");
		rejectSessionMetaCollectionWrites(
			db,
			"trailing_blank_decisions",
			"fail_marker",
			{ error: "database is locked" },
		);
		const vetoed = prepare();
		expect(
			applyPendingOperations(sessionId, db, vetoed.targets, new Set()),
		).toBe(false);
		vetoed.transcript.commit();
		expect(hash(vetoed.transcript)).toBe(lastGoodHash);
		expect(getPendingOps(db, sessionId)).toHaveLength(1);
		clearSessionMetaFixtureFault(db, "fail_marker");
		removalAttempts = 0;
		db.exec("PRAGMA busy_timeout=1");
		blocker.exec("BEGIN IMMEDIATE");
		expect(applyPendingOperations(sessionId, db, targets, new Set())).toBe(
			false,
		);
		transcript.commit();
		expect(hash(transcript)).toBe(lastGoodHash);
		expect(removalAttempts).toBe(0);
		expect(getPendingOps(db, sessionId)).toHaveLength(1);
		blocker.exec("ROLLBACK");
		const retry = prepare();
		expect(
			applyPendingOperations(sessionId, db, retry.targets, new Set()),
		).toBe(true);
		retry.transcript.commit();
		expect(hash(retry.transcript)).not.toBe(lastGoodHash);
		expect(getPendingOps(db, sessionId)).toHaveLength(0);
	} finally {
		blocker.close();
		db.close();
		rmSync(dir, { recursive: true, force: true });
	}
});

it("Pi content marker contention declines only the new decision and retries after unlock", () => {
	const dir = createTestTempDirFromPath(
		join(tmpdir(), "pi-marker-contention-"),
	);
	const path = join(dir, "context.db");
	const db = createTestDb(path);
	const blocker = new Database(path);
	try {
		expect(
			freezePiContentDecision(db, "marker-session", "reminder-strip", "prior"),
		).toBe(true);
		const prior = getPiContentDecisions(db, "marker-session");
		db.exec("PRAGMA busy_timeout=1");
		blocker.exec("BEGIN IMMEDIATE");
		expect(
			freezePiContentDecision(db, "marker-session", "reminder-strip", "next"),
		).toBe(false);
		expect(getPiContentDecisions(db, "marker-session")).toEqual(prior);
		blocker.exec("ROLLBACK");
		expect(
			freezePiContentDecision(db, "marker-session", "reminder-strip", "next"),
		).toBe(true);
		expect(getPiContentDecisions(db, "marker-session")).not.toEqual(prior);
	} finally {
		blocker.close();
		db.close();
		rmSync(dir, { recursive: true, force: true });
	}
});

it("Node Pi bootstrap retains its timeout and async admission retries a real BUSY after the writer exits", async () => {
	const dir = createTestTempDirFromPath(join(tmpdir(), "pi-node-admission-"));
	const path = join(dir, "context.db");
	const db = createTestDb(path);
	let child: Bun.Subprocess<"pipe", "pipe", "pipe"> | undefined;
	let locker:
		| Awaited<ReturnType<typeof startGatedSqliteWriteLocker>>
		| undefined;
	let stdoutClosed: Promise<void> | undefined;
	let drainStdout: (() => Promise<void>) | undefined;
	try {
		insertTag(db, "node-wait", "message", "message", 3, 1);
		queuePendingOp(db, "node-wait", 1, "drop");
		const storage = new URL(
			"../../plugin/src/features/magic-context/storage-db.ts",
			import.meta.url,
		).pathname;
		const operations = new URL(
			"../../plugin/src/hooks/magic-context/apply-operations.ts",
			import.meta.url,
		).pathname;
		const entry = join(dir, "entry.ts");
		const probe = new URL("./pi-node-sqlite-test-support.ts", import.meta.url)
			.pathname;
		writeFileSync(
			entry,
			`
import { createInterface } from "node:readline";
import { mock } from "node:test";
import { observeNodeSqliteAdmission } from ${JSON.stringify(probe)};
import { openDatabase } from ${JSON.stringify(storage)};
import { applyPendingOperations } from ${JSON.stringify(operations)};
import { withAsyncPrivilegedWriter } from ${JSON.stringify(new URL("../../plugin/src/shared/sqlite.ts", import.meta.url).pathname)};
const probe = observeNodeSqliteAdmission();
const db = openDatabase(${JSON.stringify(path)});
const stdin = createInterface({ input: process.stdin });
const commands = stdin[Symbol.asyncIterator]();
const report = (message) => process.stdout.write(JSON.stringify(message) + '\\n');
try {
  report({ ready: db.prepare('PRAGMA busy_timeout').get().timeout });
  if ((await commands.next()).value !== 'start') throw new Error('admission start missing');
  probe.attempts.length = 0;
  let now = 0;
  mock.method(performance, 'now', () => now);
  mock.timers.enable({ apis: ['setTimeout'] });
  let admitted = 0;
  const pending = withAsyncPrivilegedWriter(db, () => { admitted++; });
  void pending.catch(() => {});
  await Promise.resolve();
  now += 499;
  mock.timers.tick(499);
  await Promise.resolve();
  report({ admitted, attempts: probe.attempts, pendingOps: db.prepare('SELECT count(*) AS n FROM pending_ops').get().n });
  if ((await commands.next()).value !== 'retry') throw new Error('retry signal missing');
  now++;
  mock.timers.tick(1);
  await Promise.resolve();
  report({ admitted, attempts: probe.attempts, timeout: db.prepare('PRAGMA busy_timeout').get().timeout });
  if (admitted === 1) {
    await pending;
    const changed = applyPendingOperations('node-wait', db, new Map([[1, { setContent: () => true }]]), new Set());
    report({ changed });
    // Let the parent attach a final stdout read before this process can exit.
    if ((await commands.next()).value !== 'finish') throw new Error('finish signal missing');
  }
} finally {
  mock.timers.reset();
  mock.restoreAll();
  stdin.close();
  db.close();
  probe.restore();
}
`,
		);
		const built = await nodeWitnessStep(
			"building the Node witness",
			Bun.build({
				entrypoints: [entry],
				outdir: dir,
				target: "node",
				format: "esm",
				splitting: true,
				external: ["node:sqlite", "bun:sqlite"],
			}),
		);
		expect(built.success).toBe(true);
		child = Bun.spawn(["node", join(dir, "entry.js")], {
			stdin: "pipe",
			stdout: "pipe",
			stderr: "pipe",
			windowsHide: true,
		});
		const reader = child.stdout
			.pipeThrough(new TextDecoderStream())
			.getReader();
		const stderr = new Response(child.stderr).text();
		let output = "";
		const receive = async (): Promise<unknown> => {
			let newline = output.indexOf("\n");
			while (newline < 0) {
				const part = await reader.read();
				if (part.done)
					throw new Error(`Node witness exited early: ${await stderr}`);
				output += part.value;
				newline = output.indexOf("\n");
			}
			const line = output.slice(0, newline);
			output = output.slice(newline + 1);
			return JSON.parse(line);
		};
		const drain = async () => {
			for (;;) {
				const part = await reader.read();
				if (part.done) return;
				output += part.value;
			}
		};
		drainStdout = drain;
		expect(
			await nodeWitnessStep("waiting for the bootstrap report", receive()),
		).toEqual({ ready: 5000 });
		locker = await nodeWitnessStep(
			"waiting for the SQLite writer lock",
			startGatedSqliteWriteLocker(path),
		);
		const busy = { timeout: 25, errcode: 5 };
		try {
			child.stdin.write("start\n");
			expect(
				await nodeWitnessStep("waiting for the first BUSY report", receive()),
			).toEqual({
				admitted: 0,
				attempts: [busy],
				pendingOps: 1,
			});
		} finally {
			locker.release();
			expect(
				await nodeWitnessStep(
					"waiting for the SQLite writer exit",
					locker.exited,
				),
			).toBe(0);
		}
		child.stdin.write("retry\n");
		expect(
			await nodeWitnessStep("waiting for the retry report", receive()),
		).toEqual({
			admitted: 1,
			attempts: [busy, { timeout: 25, errcode: null }],
			timeout: 5000,
		});
		expect(
			await nodeWitnessStep("waiting for the queued-drop report", receive()),
		).toEqual({ changed: true });
		stdoutClosed = drain();
		child.stdin.write("finish\n");
		child.stdin.end();
		await nodeWitnessStep("waiting for Node stdout EOF", stdoutClosed);
		expect(output).toBe("");
		const exit = await nodeWitnessStep(
			"waiting for the Node witness exit",
			child.exited,
		);
		expect(exit, await nodeWitnessStep("reading Node stderr", stderr)).toBe(0);
		expect(getPendingOps(db, "node-wait")).toHaveLength(0);
	} finally {
		locker?.release();
		child?.kill();
		if (child) {
			await nodeWitnessStep(
				"cleaning up Node stdout",
				stdoutClosed ?? drainStdout?.() ?? Promise.resolve(),
			);
			await nodeWitnessStep("cleaning up the Node witness", child.exited);
		}
		db.close();
		rmSync(dir, { recursive: true, force: true });
	}
}, 30000);
