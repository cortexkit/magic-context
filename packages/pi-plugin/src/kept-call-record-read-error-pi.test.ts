import { afterEach, describe, expect, it } from "bun:test";
import {
	arc,
	argsOf,
	codex,
	fixture,
	type Message,
	router,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { assistantMessage, userMessage } from "./test-utils.test";

afterEach(runCleanups);

// The pass reads the session's native replay state, which holds the removal
// records, before it renders. A store that cannot be read (busy, locked, an
// I/O error) says nothing about what was recorded: the pass fails like any
// other failed store read and the handler serves the last good request or
// refuses the turn. It never renders a kept call with the marker because the
// read failed. State that reads but does not parse keeps the marker, as
// before (kept-call-recorded-removal-pi.test.ts pins that).

const hosts = [false, true] as const;
const host = (omp: boolean) => (omp ? "Oh My Pi" : "Pi");
const READ = "SELECT trailing_blank_decisions FROM session_meta";

const errors = {
	"a locked store": () =>
		Object.assign(new Error("database is locked"), { code: "SQLITE_BUSY" }),
	"an I/O error": () =>
		Object.assign(new Error("disk I/O error"), { code: "SQLITE_IOERR" }),
};

/**
 * Makes reads of the session's replay document fail with `error()` while the
 * store itself stays healthy: the next `times` reads whose call stack `match`
 * accepts.
 */
function failReplayDocumentReads(
	db: ReturnType<typeof fixture>["db"],
	error: () => Error,
	match: (stack: string) => boolean,
	times: number,
) {
	const prepare = db.prepare;
	let left = times;
	let failed = 0;
	Object.assign(db, {
		prepare(this: typeof db, sql: string, ...rest: unknown[]) {
			const statement = (prepare as (...args: unknown[]) => unknown).call(
				this,
				sql,
				...rest,
			) as Record<string | symbol, unknown>;
			if (left <= 0 || !sql.startsWith(READ)) return statement;
			if (!match(new Error().stack ?? "")) return statement;
			left--;
			failed++;
			return new Proxy(statement, {
				get(target, key) {
					if (key === "get")
						return () => {
							throw error();
						};
					const value = Reflect.get(target, key);
					return typeof value === "function" ? value.bind(target) : value;
				},
			});
		},
	});
	return {
		failed: () => failed,
		restore: () => {
			delete (db as { prepare?: unknown }).prepare;
			if (db.prepare !== prepare) Object.assign(db, { prepare });
		},
	};
}

/** A router session whose dropped call is sent with its real arguments. */
const opening = () => [
	userMessage("run", 1) as Message,
	...arc({ model: codex, withNative: true }),
	userMessage("next", 4) as Message,
];
/** The opening followed by `turns` exchanges. */
const withTurns = (turns: number): Message[] => {
	const messages = opening();
	for (let turn = 0; turn < turns; turn++)
		messages.push(
			assistantMessage(`answer ${turn}`, 100 + turn * 2) as unknown as Message,
			userMessage(`question ${turn}`, 101 + turn * 2) as Message,
		);
	return messages;
};
async function servingRealArguments(sessionId: string, omp: boolean) {
	const f = fixture(sessionId, opening(), router, {}, omp);
	await f.pass();
	f.dropRemoved();
	const real = await f.pass();
	expect(argsOf(real)).toEqual({ code: "const a = 42;" });
	return { f, real };
}

/** Runs one pass with the given reads failing; returns its request, if any. */
async function passWithFailingReads(
	f: ReturnType<typeof fixture>,
	error: () => Error,
	match: (stack: string) => boolean,
	times: number,
) {
	const reads = failReplayDocumentReads(f.db, error, match, times);
	const results = f.results.length;
	let served: Message[] | undefined;
	let refusal: unknown;
	try {
		served = await f.pass();
	} catch (caught) {
		refusal = caught;
	} finally {
		reads.restore();
	}
	return {
		served,
		refusal,
		failed: reads.failed(),
		// Whether the pass's pipeline finished and built a request.
		built: f.results.length > results,
	};
}

describe("a read of the native replay state that fails on a healthy store", () => {
	for (const omp of hosts)
		for (const [kind, error] of Object.entries(errors))
			it(`fails the pass to the last good request, and the next pass is unchanged, for ${kind} (${host(omp)})`, async () => {
				const { f, real } = await servingRealArguments(
					`read-error-${omp}-${kind}`,
					omp,
				);
				// Only the pass's own read of the recorded native state fails.
				const pass = await passWithFailingReads(
					f,
					error,
					(stack) =>
						stack.includes("getNativeReplayState") &&
						stack.includes("runPipeline"),
					1,
				);
				expect(pass.failed).toBe(1);
				expect(pass.built).toBe(false);
				expect(f.logs.join("\n")).toContain("LKG replay served");
				expect(JSON.stringify(pass.served)).toBe(JSON.stringify(real));
				expect(JSON.stringify(await f.pass())).toBe(JSON.stringify(real));
			});

	for (const omp of hosts)
		it(`never sends the marker when every read of the replay document fails for a pass (${host(omp)})`, async () => {
			const { f, real } = await servingRealArguments(`read-outage-${omp}`, omp);
			const pass = await passWithFailingReads(
				f,
				errors["a locked store"],
				() => true,
				Number.POSITIVE_INFINITY,
			);
			expect(pass.failed).toBeGreaterThan(0);
			expect(pass.built).toBe(false);
			// Served the last good request, or refused the turn.
			if (pass.served)
				expect(JSON.stringify(pass.served)).toBe(JSON.stringify(real));
			else expect(pass.refusal).toBeDefined();
			expect(JSON.stringify(await f.pass())).toBe(JSON.stringify(real));
		});

	for (const omp of hosts)
		it(`leaves the requests after the fallback byte-identical to the same session without the error (${host(omp)})`, async () => {
			// Five requests below the execute threshold, one at it, two after.
			const run = async (withError: boolean) => {
				const { f } = await servingRealArguments(
					`read-error-after-${omp}`,
					omp,
				);
				const requests: string[] = [];
				if (withError) {
					const pass = await passWithFailingReads(
						f,
						errors["a locked store"],
						(stack) =>
							stack.includes("getNativeReplayState") &&
							stack.includes("runPipeline"),
						1,
					);
					expect(f.logs.join("\n")).toContain("LKG replay served");
					requests.push(JSON.stringify(pass.served));
				} else requests.push(JSON.stringify(await f.pass()));
				for (let turn = 1; turn <= 8; turn++)
					requests.push(
						JSON.stringify(await f.pass(turn === 6 ? 90 : 0, withTurns(turn))),
					);
				runCleanups();
				return requests;
			};
			const afterError = await run(true);
			const withoutError = await run(false);
			expect(afterError).toEqual(withoutError);
		});
});

describe("a stored replay document that reads but is not JSON", () => {
	for (const omp of hosts)
		it(`keeps the marker on that pass and is not refused, as before (${host(omp)})`, async () => {
			const sessionId = `read-not-json-${omp}`;
			const { f } = await servingRealArguments(sessionId, omp);
			const tag = f.tag().tagNumber;
			f.db
				.prepare(
					"UPDATE session_meta SET trailing_blank_decisions = ? WHERE session_id = ?",
				)
				.run("{not json", sessionId);
			const results = f.results.length;
			const served = await f.pass();
			expect(f.results.length).toBeGreaterThan(results);
			expect(f.logs.join("\n")).not.toContain("LKG replay served");
			expect(argsOf(served)).toEqual({ dropped: `[dropped §${tag}§]` });
		});
});
