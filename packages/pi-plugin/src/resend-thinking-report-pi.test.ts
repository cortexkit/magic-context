import { afterEach, expect, spyOn, test } from "bun:test";
import * as decisionLog from "@magic-context/core/features/magic-context/transform-decision-log";
import { reportPiResendThinkingRemoved } from "./resend-thinking-report-pi";

// The rewrite record of a resend is bound to the first reply after the newest
// one in the branch when the request goes out; it is never made without the
// branch, where it could be bound to an older reply. The log line reports the
// rewrite either way.

let record: ReturnType<typeof spyOn> | undefined;
afterEach(() => record?.mockRestore());

test("a resend's rewrite is recorded against the newest reply in the branch", () => {
	record = spyOn(decisionLog, "recordPendingPiTransformDecision");
	const lines: string[] = [];
	reportPiResendThinkingRemoved({
		sessionId: "resend-report-branch",
		readBranchEntries: () => [
			{ type: "message", id: "u1", message: { role: "user" } },
			{ type: "message", id: "a1", message: { role: "assistant" } },
			{ type: "message", id: "u2", message: { role: "user" } },
		],
		path: "failed pass",
		log: (line) => lines.push(line),
	});
	expect(record.mock.calls).toHaveLength(1);
	const [session, decision, newest] = record.mock.calls[0] as [
		string,
		{ bustedThisPass: boolean },
		string | null,
	];
	expect(session).toBe("resend-report-branch");
	expect(decision.bustedThisPass).toBe(true);
	expect(newest).toBe("a1");
	expect(lines.join("\n")).toContain("resent request (failed pass)");
});

test("without the branch only the log line reports the rewrite", () => {
	record = spyOn(decisionLog, "recordPendingPiTransformDecision");
	const lines: string[] = [];
	reportPiResendThinkingRemoved({
		sessionId: "resend-report-no-branch",
		readBranchEntries: () => {
			throw new Error("branch unavailable");
		},
		path: "writer admission",
		log: (line) => lines.push(line),
	});
	expect(record.mock.calls).toHaveLength(0);
	expect(lines.join("\n")).toContain(
		"resent request (writer admission) goes out without kept signed reasoning",
	);
});
