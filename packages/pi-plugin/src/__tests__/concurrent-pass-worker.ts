import { __setScheduleStartupMaintenanceOnOpenForTests } from "@magic-context/core/features/magic-context/storage-db";
import {
	getTagsBySession,
	updateTagStatus,
} from "@magic-context/core/features/magic-context/storage-tags";
import { __test, registerPiContextHandler } from "../context-handler";
import { setPiTransformTimingObserver } from "../context-perf-hooks";
import { __setPiTagSnapshotWorkerForTests } from "../tag-snapshot-pi";
import { startPiTagSnapshotWorker } from "../tag-snapshot-worker-client-pi";
import {
	createFakePi,
	createTestDb,
	fakeContext,
	type PiMessage,
} from "../test-utils.test";

/*
 * One of two Pi processes with the same session open: a worker thread, so all
 * module state (taggers, pass generations, tag snapshots) is its own, with its
 * own connection to the shared store file. A pass can be stopped at a named
 * point. The whole thread blocks there, also inside synchronous pipeline
 * stages, the way the operating system can suspend a process anywhere.
 */

declare const self: Worker;

export interface ConcurrentPassRequest {
	id: number;
	path: string;
	sessionId: string;
	entries: { id: string; message: PiMessage }[];
	/** Mark this tag dropped in the store as the pass starts. */
	drop?: number;
	stopAt?: string;
	/** Int32Array over shared memory; the parent sets it to 1 to continue. */
	gate?: SharedArrayBuffer;
}

export interface ConcurrentPassResult {
	messages?: PiMessage[];
	error?: string;
	/** Snapshot workers started by this pass. */
	loads: number;
	tags: { tagNumber: number; messageId: string; status: string }[];
}

delete process.env.OPENCODE_DB;
__setScheduleStartupMaintenanceOnOpenForTests(false);

type Handler = (
	event: { messages: PiMessage[] },
	ctx: unknown,
) => Promise<{ messages: PiMessage[] } | undefined>;

let open: { db: ReturnType<typeof createTestDb>; handler: Handler } | undefined;
let loads = 0;
let request: ConcurrentPassRequest | undefined;

function reach(point: string): void {
	if (request?.stopAt !== point || !request.gate) return;
	request.stopAt = undefined;
	postMessage({ id: request.id, stopped: point });
	Atomics.wait(new Int32Array(request.gate), 0, 0);
}

setPiTransformTimingObserver((sample) => {
	if (sample.sessionId === request?.sessionId) reach(sample.stage);
});
__test.setBeforePipelineForTests(async () => reach("before pipeline"));

async function pass(
	next: ConcurrentPassRequest,
): Promise<ConcurrentPassResult> {
	request = next;
	loads = 0;
	if (!open) {
		const db = createTestDb(next.path);
		__setPiTagSnapshotWorkerForTests(db, (job, cached, cachedFallback) => {
			loads++;
			return startPiTagSnapshotWorker(job, {
				cached,
				cachedFallback,
				beforeAck: async () => reach("tag load"),
			});
		});
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, { db, protectedTags: 0 });
		open = { db, handler: fake.handlers.get("context") as unknown as Handler };
	}
	const { db, handler } = open;
	if (next.drop !== undefined)
		updateTagStatus(db, next.sessionId, next.drop, "dropped");
	const messages = structuredClone(next.entries.map((entry) => entry.message));
	const base = fakeContext(next.sessionId, process.cwd());
	const ctx = {
		...base,
		sessionManager: {
			...base.sessionManager,
			getBranch: () => {
				// The branch is read after the tags were loaded and before the
				// pass asks for the writer lock.
				reach("before admission");
				return messages.map((message, index) => ({
					type: "message",
					id: next.entries[index]?.id ?? "",
					message,
				}));
			},
		},
	};
	let result: ConcurrentPassResult;
	try {
		const output = await handler({ messages }, ctx);
		result = { messages: output?.messages, loads, tags: [] };
	} catch (error) {
		result = {
			error: error instanceof Error ? error.message : String(error),
			loads,
			tags: [],
		};
	}
	result.tags = getTagsBySession(db, next.sessionId).map((tag) => ({
		tagNumber: tag.tagNumber,
		messageId: tag.messageId,
		status: tag.status,
	}));
	return result;
}

self.onmessage = async (event: MessageEvent<ConcurrentPassRequest>) => {
	const { id } = event.data;
	try {
		postMessage({ id, result: await pass(event.data) });
	} catch (error) {
		postMessage({
			id,
			failed: error instanceof Error ? error.stack : String(error),
		});
	}
};
postMessage({ ready: true });
