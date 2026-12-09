import { spyOn } from "bun:test";
import { __setScheduleStartupMaintenanceOnOpenForTests } from "@magic-context/core/features/magic-context/storage-db";
import { handlePiProviderFailure } from "../provider-error-recovery-pi";
import { forgetPiRichTextSettleStateForTests } from "../rich-text-settle-time-pi";
import { fixture, type Message, opus, runCleanups } from "./kept-call-fixture";
import {
	type Fixture,
	type ModelPassRequest,
	runModelCheck,
	runModelPass,
} from "./rich-text-model-process";

/*
 * The second Oh My Pi process of the generated rich-row sequences: a worker
 * thread, so every module of the plugin has its own state here (its saved
 * request, its record of the bytes it sent, its flush signals, its tag
 * snapshot), and its handler opens its own connection to the same store
 * file as the test's process. It answers one request at a time.
 */

declare const self: Worker;

// The same settings the package's test preload makes for the test process.
delete process.env.OPENCODE_DB;
__setScheduleStartupMaintenanceOnOpenForTests(false);

let clock = 0;
spyOn(Date, "now").mockImplementation(() => clock);
let current: { f: Fixture; session: string } | undefined;

type Request =
	| {
			op: "open";
			session: string;
			path: string;
			options: Record<string, unknown>;
			clock: number;
	  }
	| { op: "pass"; request: ModelPassRequest }
	| { op: "flush"; clock: number }
	| { op: "check"; served: Message[]; clock: number }
	| { op: "restart"; clock: number }
	| { op: "reject"; message: Message; clock: number }
	| { op: "close" };

async function answer(request: Request): Promise<unknown> {
	if (request.op === "open") {
		clock = request.clock;
		runCleanups();
		current = {
			f: fixture(
				request.session,
				[],
				opus,
				request.options,
				true,
				request.path,
			),
			session: request.session,
		};
		return true;
	}
	if (request.op === "close") {
		runCleanups();
		current = undefined;
		return true;
	}
	if (!current) throw new Error("the second process has no open session");
	const { f, session } = current;
	switch (request.op) {
		case "pass":
			clock = request.request.clock;
			return runModelPass(f, session, request.request);
		case "flush":
			clock = request.clock;
			await f.flush();
			return true;
		case "check":
			clock = request.clock;
			return runModelCheck(f, request.served);
		case "restart":
			clock = request.clock;
			f.restart();
			forgetPiRichTextSettleStateForTests(f.db);
			return true;
		case "reject":
			clock = request.clock;
			return handlePiProviderFailure({
				db: f.db,
				sessionId: session,
				message: request.message,
			});
	}
}

self.onmessage = async (
	event: MessageEvent<{ id: number; request: Request }>,
) => {
	const { id, request } = event.data;
	try {
		postMessage({ id, value: await answer(request) });
	} catch (error) {
		postMessage({
			id,
			error:
				error instanceof Error ? (error.stack ?? error.message) : String(error),
		});
	}
};
