import { afterEach, expect, it } from "bun:test";
import { join } from "node:path";
import {
	getPendingOps,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	arc,
	argsOf,
	CALL,
	codex,
	fixture,
	type Message,
	opus,
	resultOf,
	router,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { NATIVE_TOOL_REMOVAL_MARKER } from "./native-replay-pi";
import {
	assistantMessage,
	heavyReasoningUsage,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

const cleanups: (() => void)[] = [];
afterEach(() => {
	runCleanups();
	for (const cleanup of cleanups.splice(0)) cleanup();
});

const code = "const activeCode = 1;\n".repeat(200);
const signature = `signed-over:${code}`;

for (const omp of [false, true]) {
	for (const direct of [false, true]) {
		const route = direct ? "Anthropic's own API" : "Claude gateway";
		it(`a real /ctx-flush during a thinking hold preserves ${direct ? "the release's marker" : "real arguments"} on ${route} (${omp ? "OMP" : "Pi"})`, async () => {
			const sid = `held-flush-${direct}-${omp}`;
			const model = direct ? opus : { ...opus, provider: "claude-gateway" };
			const opening = [
				userMessage("run", 1) as Message,
				...arc({ model, input: code }),
			];
			const f = fixture(sid, opening, model, {}, omp);
			await f.pass(10);
			const tag = f.tag();
			expect(tag.status).toBe("active");
			const openTurn = [
				...opening,
				assistantMessage("next step", 4, {
					api: model.api,
					provider: model.provider,
					model: model.id,
					usage: heavyReasoningUsage(),
					content: [
						{
							type: "thinking",
							thinking: "reasoning over the active call",
							thinkingSignature: signature,
						},
						{
							type: "toolCall",
							id: "call-b|fc-b",
							name: "codemode",
							arguments: { code: "b" },
						},
					],
				}) as Message,
				toolResultMessage("call-b|fc-b", "result b", 5) as Message,
			];
			const served = await f.pass(10, openTurn);
			expect(argsOf(served)).toEqual({ code });
			queuePendingOp(f.db, sid, tag.tagNumber, "drop");
			expect(getPendingOps(f.db, sid)).toHaveLength(1);
			// Enroll from the router first so the Anthropic pass, not just the
			// command, must enforce the direct-API exception.
			await f.flush(direct && omp ? router : model);
			expect(getPendingOps(f.db, sid)).toHaveLength(0);
			const placeholder = `[dropped §${tag.tagNumber}§]`;
			// The flush already changed the dropped result in front of the held
			// thinking, so the first pass after it is the deciding pass: not held,
			// every signed block removed. The pass after it is a cache hit.
			let first: Message[] | undefined;
			for (let i = 0; i < 2; i++) {
				const held = await f.pass(10, openTurn);
				if (i === 0) {
					expect(f.permitted()).toBe(true);
					first = held;
				} else {
					expect(JSON.stringify(held)).toBe(JSON.stringify(first));
					expect(
						(f.results.at(-1) as { bustedThisPass?: boolean }).bustedThisPass,
					).toBe(false);
				}
				expect(f.tag()).toMatchObject({
					status: "dropped",
					dropMode: direct ? "full" : "skeleton_real",
				});
				expect(argsOf(held)).toEqual(
					direct ? { dropped: placeholder } : { code },
				);
				expect(resultOf(held, CALL)).toEqual([
					{ type: "text", text: placeholder },
				]);
				expect(JSON.stringify(held)).not.toContain(JSON.stringify(signature));
				expect(JSON.stringify(held)).not.toContain('"type":"thinking"');
			}
			const closedTurn = [...openTurn, userMessage("continue", 6) as Message];
			const released = await f.pass(90, closedTurn);
			expect(f.permitted()).toBe(true);
			expect(f.tag().dropMode).toBe(direct ? "full" : "skeleton_real");
			expect(argsOf(released)).toEqual(
				direct ? { dropped: placeholder } : { code },
			);
		});
	}
}

it("does not persist a kept decision over a removal committed by another process", async () => {
	const { dir, cleanup } = createTestTempDir("mc-flush-race-");
	cleanups.push(cleanup);
	const databasePath = join(dir, "context.db");
	const sid = "flushed-tool-removal-race";
	const history = [
		userMessage("run", 1) as Message,
		...arc({ model: router, withNative: true, input: code }),
		userMessage("continue", 4) as Message,
	];
	const f = fixture(sid, history, router, {}, false, databasePath);
	await f.pass(10);
	queuePendingOp(f.db, sid, f.tag().tagNumber, "drop");
	await f.flush();
	expect(f.records()).toEqual([]);

	// Let the other process commit after the first read has returned its old
	// snapshot but before this pass begins the deciding write transaction.
	const prepare = f.db.prepare;
	let otherProcessCommitted = false;
	try {
		Object.assign(f.db, {
			prepare(query: string) {
				const statement = prepare.call(f.db, query);
				if (
					otherProcessCommitted ||
					!query.startsWith(
						"SELECT trailing_blank_decisions FROM session_meta",
					) ||
					!new Error().stack?.includes("runPipeline")
				)
					return statement;
				return new Proxy(statement, {
					get(target, key) {
						if (key === "get")
							return (...parameters: Parameters<typeof statement.get>) => {
								const old = statement.get(...parameters);
								if (otherProcessCommitted) return old;
								const other = Bun.spawnSync(
									[
										process.execPath,
										"-e",
										`
								import { setHarness } from "@magic-context/core/shared/harness";
								import { createSqliteTurnDatabase } from "@magic-context/core/shared/sqlite";
								import { saveNativeToolInputs } from "@magic-context/core/features/magic-context/storage-native-replay";
								setHarness("pi");
								const db = createSqliteTurnDatabase(${JSON.stringify(databasePath)});
								saveNativeToolInputs(db, ${JSON.stringify(sid)}, new Map([[${JSON.stringify(CALL)}, ${JSON.stringify(NATIVE_TOOL_REMOVAL_MARKER)}]]));
								db.close();`,
									],
									{ cwd: join(import.meta.dir, ".."), windowsHide: true },
								);
								if (other.exitCode !== 0)
									throw new Error(other.stderr.toString());
								otherProcessCommitted = true;
								return old;
							};
						const value = Reflect.get(target, key);
						return typeof value === "function" ? value.bind(target) : value;
					},
				});
			},
		});
		expect(argsOf(await f.pass(10))).toEqual({ code });
	} finally {
		Object.assign(f.db, { prepare });
	}
	expect(otherProcessCommitted).toBe(true);
	expect(f.tag().dropMode).toBe("full");
	expect(f.records()).toEqual([[CALL, NATIVE_TOOL_REMOVAL_MARKER]]);
	expect(argsOf(await f.pass(10, history, codex))).toBeUndefined();
});
