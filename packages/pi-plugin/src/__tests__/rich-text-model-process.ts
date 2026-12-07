import { spyOn } from "bun:test";
import * as settledStore from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import * as storage from "@magic-context/core/features/magic-context/storage";
import { getSlot } from "@magic-context/core/hooks/magic-context/lkg-slot";
import * as servedCheck from "@magic-context/core/hooks/magic-context/served-check";
import * as logger from "@magic-context/core/shared/logger";
import { Database } from "@magic-context/core/shared/sqlite";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import { observePiWriterAdmission } from "../pi-writer-admission-test-support";
import * as recovery from "../provider-error-recovery-pi";
import { piRichTextReplayMarked } from "../rich-text-settle-time-pi";
import * as tagSnapshot from "../tag-snapshot-pi";
import type { fixture, Message } from "./kept-call-fixture";
import type { RichMessage } from "./rich-text-host-view";

/*
 * One pass of the generated rich-row sequences (rich-text-sequences.test.ts)
 * with the events the model puts around it, run inside the process that owns
 * the handler: the test's own process, or the second process, a worker thread
 * with its own module state and its own connection to the same store file
 * (rich-text-model-worker.ts). Both run this same code.
 */

export type Fixture = ReturnType<typeof fixture>;

/** How another writer changes a rich list after the pass took its snapshot. */
export type WriterMutation =
	| "appendEmpty"
	| "replaceText"
	| "addElement"
	| "removeElement"
	| "reorder"
	| "imageAttributes";

export const WRITER_MUTATIONS: readonly WriterMutation[] = [
	"appendEmpty",
	"replaceText",
	"addElement",
	"removeElement",
	"reorder",
	"imageAttributes",
];

const flatList = (rich: unknown): unknown[] =>
	Array.isArray(rich) ? [...rich] : rich === undefined ? [] : [rich];

/** The list another writer leaves, as a pure function of the list it found. */
export function mutateRichList(
	rich: unknown,
	mutation: WriterMutation,
	tag: string,
): unknown[] {
	const list = flatList(rich);
	switch (mutation) {
		case "appendEmpty":
			return [...list, ""];
		case "replaceText": {
			const index = list.findIndex((part) => typeof part === "string");
			if (index < 0) return [`${tag} `, ...list];
			const copy = [...list];
			copy[index] = `${tag} ${String(copy[index])}`;
			return copy;
		}
		case "addElement":
			return [...list, { type: "mention", url: `issue://${tag}`, label: tag }];
		case "removeElement":
			return list.length > 1 ? list.slice(0, -1) : [`${tag}`];
		case "reorder":
			return list.length > 1 ? [...list.slice(1), list[0]] : [tag, ...list];
		case "imageAttributes":
			return list.map((part) =>
				part && typeof part === "object" && (part as Message).type === "image"
					? { ...(part as Message), dims: { w: 640, h: 480 } }
					: part,
			);
	}
}

export interface ModelPassRequest {
	percent: number;
	input: RichMessage[];
	/**
	 * The model clock while the pass runs. Each process replaces Date.now for
	 * its whole life and reads the clock of the request it runs.
	 */
	clock: number;
	store: "stored" | "failed" | "unconfirmed";
	writer?: { target: number; mutation: WriterMutation; tag: string };
	/** The pass fails after its pipeline, the way a late refusal does. */
	failNext: boolean;
	/** Another connection holds the store's writer lock as the pass begins. */
	lockWriter: boolean;
	/** The store's tag read fails while a resent request is prepared. */
	unreadable: boolean;
	/** Rows that reach the pass without a session entry (by timestamp). */
	idless: readonly number[];
	/** Rows of a pair the host has given entry ids (by timestamp). */
	pairTimes: readonly number[];
	/** The store file, for the connection that holds the writer lock. */
	path?: string;
}

export interface ModelPassResult {
	out?: RichMessage[];
	refused?: string;
	/** The handler served a resent request (noteServedReplay was called). */
	replayed: boolean;
	/** The resent request was the writer-admission replay. */
	admission: boolean;
	/** The resent request was the held tag-identity replay. */
	held: boolean;
	busted?: boolean;
	/** Whether the pass's last pipeline run had rebuild permission. */
	permitted?: boolean;
	/** Whether the replay mark is set after the pass (trace only). */
	marked: boolean;
	/** How many store reads the `unreadable` event made fail. */
	unreadableHits: number;
	/** The handler's session log lines during the pass. */
	sessionLogs: string[];
	logs: string[];
	/** The list the other writer left on the target row, if it ran. */
	written?: unknown[];
	/** This process's saved request as the pass began (its JSON), if any. */
	savedBefore?: string;
}

export async function runModelPass(
	f: Fixture,
	session: string,
	request: ModelPassRequest,
): Promise<ModelPassResult> {
	const spies: { mockRestore: () => void }[] = [];
	const logsBefore = f.logs.length;
	if (request.store === "failed")
		spies.push(
			spyOn(settledStore, "recordPiRichTextRowsSettledAt").mockImplementation(
				() => false,
			),
			spyOn(settledStore, "movePiRichTextRowsSettledAt").mockImplementation(
				() => false,
			),
		);
	if (request.store === "unconfirmed") {
		const prepare = f.db.prepare.bind(f.db);
		let inserted = false;
		spies.push(
			spyOn(f.db, "prepare").mockImplementation(((sql: string) => {
				const stack = new Error().stack ?? "";
				const inWrite =
					stack.includes("recordPiRichTextRowsSettledAt") ||
					stack.includes("movePiRichTextRowsSettledAt");
				if (inWrite && sql.includes("INSERT INTO schema_migrations_meta"))
					inserted = true;
				else if (
					inWrite &&
					inserted &&
					sql.includes("SELECT value FROM schema_migrations_meta")
				) {
					inserted = false;
					return {
						get: () => {
							throw new Error("confirmation read failed after the write");
						},
					};
				}
				return prepare(sql);
			}) as never),
		);
	}
	let live: RichMessage | undefined;
	let written: unknown[] | undefined;
	if (request.writer) {
		const writer = request.writer;
		const original = recovery.resolvePiBindingStripOrder;
		spies.push(
			spyOn(recovery, "resolvePiBindingStripOrder").mockImplementation(
				(args) => {
					if (live?.richText && written === undefined) {
						written = mutateRichList(
							live.richText,
							writer.mutation,
							writer.tag,
						);
						live.richText = written;
					}
					return original(args);
				},
			),
		);
	}
	let unreadableHits = 0;
	if (request.unreadable) {
		// Only reads made while a resent request is brought up to the store
		// fail; the pass's own reads are left alone.
		const read = tagSnapshot.getPiPassTagSnapshotView;
		spies.push(
			spyOn(tagSnapshot, "getPiPassTagSnapshotView").mockImplementation(
				(db, id) => {
					if (
						(new Error().stack ?? "").includes("applyPiStoredStateToReplay")
					) {
						unreadableHits += 1;
						throw new Error("the store cannot be read");
					}
					return read(db, id);
				},
			),
		);
	}
	if (request.failNext) f.failNextAfterPipeline();
	const replays = spyOn(servedCheck, "noteServedReplay");
	spies.push(replays);
	// Another connection holds the writer lock until the handler's first
	// retry has had its chance to resend the saved request; it is released
	// right after that chance, so the outcome is decided by the handler's own
	// steps, not by a timer.
	let locker: Database | undefined;
	const release = () => {
		if (!locker) return;
		try {
			locker.exec("ROLLBACK");
		} finally {
			closeQuietly(locker);
			locker = undefined;
		}
	};
	let busyTimeout: number | undefined;
	if (request.lockWriter && request.path) {
		const admission = observePiWriterAdmission(undefined, release);
		spies.push({ mockRestore: () => admission.restore() });
		busyTimeout = (
			f.db.prepare("PRAGMA busy_timeout").get() as { timeout?: number }
		)?.timeout;
		f.db.exec("PRAGMA busy_timeout=0");
		locker = new Database(request.path);
		// A process's background work (a deferred write after its last pass)
		// can still hold the writer for a moment; the lock is taken after it.
		locker.exec("PRAGMA busy_timeout=30000");
		locker.exec("BEGIN IMMEDIATE");
		// The fixture writes session meta before each pass; under the held lock
		// only the handler's own writer admission may wait.
		spies.push(
			spyOn(storage, "updateSessionMeta").mockImplementation(
				() => undefined as never,
			),
		);
	}
	const savedBefore = getSlot(session)?.jsonPrefix;
	const idless = new Set(request.idless);
	const pairTimes = new Set(request.pairTimes);
	const result: ModelPassResult = {
		replayed: false,
		admission: false,
		held: false,
		marked: false,
		unreadableHits: 0,
		logs: [],
		sessionLogs: [],
	};
	const sessionLog = logger.sessionLog;
	spies.push(
		spyOn(logger, "sessionLog").mockImplementation((id, ...parts) => {
			result.sessionLogs.push(parts.map(String).join(" ").slice(0, 300));
			return sessionLog(id, ...parts);
		}),
	);
	try {
		result.out = (await f.pass(
			request.percent,
			request.input,
			undefined,
			undefined,
			{
				onBranch: (message) => !idless.has(message.timestamp as number),
				idOf: (message, index) => {
					if (message.timestamp === request.writer?.target) live = message;
					// The two rows of a pair share a timestamp; once the host gives
					// them entry ids they are told apart by place.
					return pairTimes.has(message.timestamp as number)
						? `entry-${String(message.timestamp)}-${index}`
						: `entry-${String(message.timestamp)}`;
				},
			},
		)) as RichMessage[];
	} catch (error) {
		result.refused = error instanceof Error ? error.message : String(error);
	} finally {
		release();
		result.replayed = replays.mock.calls.length > 0;
		// The writer-admission replay is the one recovery that starts as a
		// writer retry and is served without a failed pass behind it.
		const passLogs = f.logs.slice(logsBefore);
		result.admission =
			result.replayed &&
			passLogs.some((line) => line.includes("attempt=writer_retry")) &&
			!passLogs.some((line) => line.includes("attempt=failed_pass")) &&
			passLogs.some((line) => line.includes("LKG replay served"));
		for (const spy of spies.reverse()) spy.mockRestore();
		if (busyTimeout !== undefined)
			f.db.exec(`PRAGMA busy_timeout=${busyTimeout}`);
	}
	result.held =
		result.replayed &&
		f.logs
			.slice(logsBefore)
			.some((line) => line.includes("replaying the served prefix"));
	result.busted = (
		f.results.at(-1) as { bustedThisPass?: boolean } | undefined
	)?.bustedThisPass;
	result.permitted = f.results.at(-1)?.prefixBustPermitted;
	result.marked = piRichTextReplayMarked(f.db, session);
	result.logs = f.logs.slice(logsBefore);
	result.written = written;
	result.savedBefore = savedBefore;
	result.unreadableHits = unreadableHits;
	return result;
}

/** The request check over `served`: whether it lets the request go out. */
export async function runModelCheck(
	f: Fixture,
	served: Message[],
): Promise<boolean> {
	try {
		return (await f.check(served)) !== undefined;
	} catch {
		return false;
	}
}
