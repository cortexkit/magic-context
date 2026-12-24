import { afterAll, beforeAll, expect, test } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import type {
	ConcurrentPassRequest,
	ConcurrentPassResult,
} from "./__tests__/concurrent-pass-worker";
import {
	assistantMessage,
	createTestDb,
	type PiMessage,
	textOf,
	userMessage,
} from "./test-utils.test";

/*
 * Two processes with one session open, each on its own branch of it, each
 * tagging its newest message and dropping a tag while the other prepares a
 * turn. Every pair of stop points is run: the first pass stops at its point,
 * the second one runs until its own, the first finishes, then the second.
 */

const POINTS = [
	"tag load",
	"before admission",
	"before pipeline",
	"tagSnapshotSync",
	"fallbackIdentityAndAdoption",
	"tagMessages",
	"getDroppedTagsByNumbers",
	"getTagsBySessionSnapshot",
	"runPipeline",
] as const;
/** Writes made while a pass is stopped before this point reach that pass. */
const BEFORE_PIPELINE = ["tag load", "before admission", "before pipeline"];

class PiProcess {
	private readonly worker = new Worker(
		new URL("./__tests__/concurrent-pass-worker.ts", import.meta.url).href,
	);
	private nextId = 0;
	/** A request posted before the worker's modules are loaded would be lost. */
	readonly ready = new Promise<void>((resolve) => {
		this.worker.addEventListener("message", () => resolve(), { once: true });
	});

	/** Start a pass; `stopped` settles at its stop point or when the pass ends first. */
	start(request: Omit<ConcurrentPassRequest, "id" | "gate">) {
		const id = ++this.nextId;
		const gate = new SharedArrayBuffer(4);
		const stopped = Promise.withResolvers<string | undefined>();
		const done = Promise.withResolvers<ConcurrentPassResult>();
		const listen = (
			event: MessageEvent<{
				id: number;
				stopped?: string;
				failed?: string;
				result?: ConcurrentPassResult;
			}>,
		) => {
			if (event.data.id !== id) return;
			if (event.data.stopped) return stopped.resolve(event.data.stopped);
			this.worker.removeEventListener("message", listen);
			stopped.resolve(undefined);
			if (event.data.result) done.resolve(event.data.result);
			else done.reject(new Error(event.data.failed));
		};
		this.worker.addEventListener("message", listen);
		this.worker.postMessage({ ...request, id, gate });
		return {
			stopped: stopped.promise,
			done: done.promise,
			resume: () => {
				const view = new Int32Array(gate);
				Atomics.store(view, 0, 1);
				Atomics.notify(view, 0);
				return done.promise;
			},
		};
	}

	close() {
		this.worker.terminate();
	}
}

let root: string;
let path: string;
let first: PiProcess;
let second: PiProcess;

beforeAll(async () => {
	root = createTestTempDirFromPath(join(tmpdir(), "pi-concurrent-pass-"));
	path = join(root, "context.db");
	createTestDb(path).close();
	first = new PiProcess();
	second = new PiProcess();
	await Promise.all([first.ready, second.ready]);
});

afterAll(() => {
	first.close();
	second.close();
	rmSync(root, { recursive: true, force: true });
});

const shared = [
	{ id: "entry-1", message: userMessage("Shared question.", 1) },
	{ id: "entry-2", message: assistantMessage("Shared answer.", 2) },
	{ id: "entry-3", message: userMessage("Shared follow-up.", 3) },
];

function served(result: ConcurrentPassResult): string[] {
	expect(result.error).toBeUndefined();
	const messages = result.messages as PiMessage[];
	expect(messages).toHaveLength(4);
	return messages.map(textOf);
}

for (const [index, firstPoint] of POINTS.entries()) {
	test(`two processes on one session both send their turn: first stopped at ${firstPoint}`, async () => {
		for (const secondPoint of POINTS) {
			const sessionId = `concurrent-${index}-${secondPoint}`;
			const where = `first at ${firstPoint}, second at ${secondPoint}`;
			const common = { path, sessionId };
			await first.start({ ...common, entries: shared }).done;
			// Leaves the first process's loaded tags behind the store, so its
			// next pass has to load them.
			await second.start({ ...common, entries: shared, drop: 3 }).done;

			const own = (process: string) => [
				...shared,
				{
					id: `entry-${process}`,
					message: userMessage(`Newest of ${process}.`, 4),
				},
			];
			const a = first.start({
				...common,
				entries: own("first"),
				drop: 1,
				stopAt: firstPoint,
			});
			expect(await a.stopped, where).toBe(firstPoint);
			const b = second.start({
				...common,
				entries: own("second"),
				drop: 2,
				stopAt: secondPoint,
			});
			expect(await b.stopped, where).toBe(secondPoint);
			const aResult = await a.resume();
			const bResult = await b.resume();
			const aTexts = served(aResult);
			const bTexts = served(bResult);

			// The first process's drop was committed before the second pass
			// began. The second's reaches the first pass only while that pass
			// has not started its pipeline.
			expect(aTexts[0], where).toBe("[dropped §1§]");
			expect(aTexts[1], where).toBe(
				BEFORE_PIPELINE.includes(firstPoint)
					? "[dropped §2§]"
					: "§2§ Shared answer.",
			);
			expect(aTexts[2], where).toBe("[dropped §3§]");
			expect(bTexts.slice(0, 3), where).toEqual([
				"[dropped §1§]",
				"[dropped §2§]",
				"[dropped §3§]",
			]);

			// Each request names its newest message by the number the store has
			// for that message, and the two never share a number.
			const numberOf = (process: string) =>
				bResult.tags.filter((tag) => tag.messageId === `entry-${process}:p0`);
			const [aTag, ...aRest] = numberOf("first");
			const [bTag, ...bRest] = numberOf("second");
			expect([...aRest, ...bRest], where).toEqual([]);
			expect(aTag?.tagNumber, where).not.toBe(bTag?.tagNumber);
			expect(aTexts[3], where).toBe(`§${aTag?.tagNumber}§ Newest of first.`);
			expect(bTexts[3], where).toBe(`§${bTag?.tagNumber}§ Newest of second.`);

			// The next pass of each has what the other wrote.
			const aNext = await first.start({ ...common, entries: own("first") })
				.done;
			const bNext = await second.start({ ...common, entries: own("second") })
				.done;
			expect(served(aNext), where).toEqual([
				"[dropped §1§]",
				"[dropped §2§]",
				"[dropped §3§]",
				aTexts[3] as string,
			]);
			expect(served(bNext), where).toEqual(bTexts);
		}
	}, 120_000);
}
