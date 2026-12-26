/**
 * Regression coverage for the Pi `ctx_reduce` tool.
 *
 * Pin the parity-critical behaviors against OpenCode's
 * `packages/plugin/src/tools/ctx-reduce/tools.ts`:
 *
 *   1. Range parsing accepts comma-separated and dash ranges
 *   2. Unknown tag IDs are rejected
 *   3. Compaction-survivor tags are rejected
 *   4. Protected-tag deferral
 *   5. Idempotent dedup of already-queued / already-dropped IDs
 *
 * These contracts must not regress — agents rely on the exact response
 * messaging to know which drops are immediate vs deferred.
 */

import { describe, expect, it, spyOn } from "bun:test";
import { readFileSync } from "node:fs";
import {
	getPendingOps,
	queuePendingOp,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import * as tags from "@magic-context/core/features/magic-context/storage-tags";
import {
	insertTag,
	markWhitespaceAssistantTagInert,
	TAG_SELECT_COLUMNS,
	updateTagStatus,
	updateTagTokenCount,
} from "@magic-context/core/features/magic-context/storage-tags";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import { formatCtxReduceReply } from "@magic-context/core/tools/ctx-reduce/constants";
import { createTestDb, fakeContext } from "../test-utils.test";
import { createCtxReduceTool } from "./ctx-reduce";

function seedTags(
	db: ReturnType<typeof createTestDb>,
	sessionId: string,
	specs: Array<{
		tagNumber: number;
		messageId: string;
		status?: "active" | "dropped" | "compacted";
	}>,
): void {
	for (const spec of specs) {
		insertTag(db, sessionId, spec.messageId, "text", 100, spec.tagNumber);
		if (spec.status && spec.status !== "active") {
			updateTagStatus(db, sessionId, spec.tagNumber, spec.status);
		}
	}
	updateSessionMeta(db, sessionId, { counter: specs.length });
}

async function callDrop(args: {
	db: ReturnType<typeof createTestDb>;
	sessionId: string;
	drop: string;
	protectedTags?: number;
	floor?: number;
	protectedTokens?: number;
	protectedTools?: Readonly<Record<string, number>>;
}) {
	const tool = createCtxReduceTool({
		db: args.db,
		protectedTags: args.protectedTags,
		floor: args.floor,
		protectedTokens: args.protectedTokens,
		protectedTools: args.protectedTools,
	});
	const result = await tool.execute(
		"call-1",
		{ drop: args.drop },
		new AbortController().signal,
		undefined,
		fakeContext(args.sessionId) as never,
	);
	const text = (result.content[0] as { text: string }).text;
	return { result, text, isError: result.isError === true };
}

describe("Pi ctx_reduce tool", () => {
	it("reads only requested tag rows and matches the full-ledger reply and queue", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-targeted";
		try {
			db.transaction(() => {
				for (let n = 1; n <= 50_000; n++) {
					const type = n === 2 ? "tool" : "message";
					insertTag(
						db,
						sessionId,
						`message-${n}`,
						type,
						100,
						n,
						0,
						n === 2 ? "CTX_REDUCE" : null,
					);
				}
				updateTagStatus(db, sessionId, 3, "dropped");
				markWhitespaceAssistantTagInert(db, sessionId, 4, "message-4");
				updateTagStatus(db, sessionId, 6, "compacted");
				insertTag(db, "other-session", "collision", "message", 100, 50_001);
			})();
			const prepare = db.prepare.bind(db);
			let rowsRead = 0;
			const trace = spyOn(db, "prepare").mockImplementation((sql) => {
				const statement = prepare(sql);
				if (
					!sql.startsWith(
						`SELECT ${TAG_SELECT_COLUMNS} FROM tags WHERE session_id = ?`,
					)
				)
					return statement;
				return {
					all(...args: unknown[]) {
						const rows = statement.all(...args);
						rowsRead += rows.length;
						return rows;
					},
				} as typeof statement;
			});
			const run = async (drop: string) => {
				db.prepare("DELETE FROM pending_ops WHERE session_id = ?").run(
					sessionId,
				);
				queuePendingOp(db, sessionId, 5, "drop", 1);
				rowsRead = 0;
				const { result } = await callDrop({ db, sessionId, drop });
				const ops = getPendingOps(db, sessionId).map(
					({ tagId, operation }) => ({
						tagId,
						operation,
					}),
				);
				return { result, ops };
			};
			try {
				for (const [drop, expectedRows] of [
					["50000,2,3,4,5,50000", 5],
					["2,6,6", 2],
					["1,50001,50001", 1],
					["10-1009", 1000],
				] as const) {
					// Run the same command with the former full-ledger read so only
					// row selection differs between the reference and the real tool.
					const reference = spyOn(tags, "getTagsByNumbers").mockImplementation(
						(database, session) => tags.getTagsBySession(database, session),
					);
					const old = await run(drop).finally(() => reference.mockRestore());
					expect(rowsRead).toBe(50_000);
					expect(await run(drop)).toEqual(old);
					expect(rowsRead).toBe(expectedRows);
				}
			} finally {
				trace.mockRestore();
			}
		} finally {
			closeQuietly(db);
		}
	});

	it("matches the shared cross-runtime ctx_reduce reply cases", () => {
		const cases = JSON.parse(
			readFileSync(
				new URL(
					"../../../plugin/src/tools/ctx-reduce/reply-cases.json",
					import.meta.url,
				),
				"utf8",
			),
		) as Array<{
			label: string;
			stamped: number;
			self_stamps: number;
			expected: string;
		}>;
		for (const replyCase of cases) {
			expect(
				formatCtxReduceReply(replyCase.stamped, replyCase.self_stamps),
				replyCase.label,
			).toBe(replyCase.expected);
		}
	});

	it("refuses empty drop filler without queuing a phantom command", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-empty";
		try {
			seedTags(db, sessionId, [{ tagNumber: 1, messageId: "m1" }]);
			const omitted = await callDrop({
				db,
				sessionId,
				drop: undefined as never,
			});
			const empty = await callDrop({ db, sessionId, drop: "" });
			expect(empty.text).toBe(omitted.text);
			expect(empty.isError).toBe(true);
			expect(empty.text).toBe(
				`Error: 'drop' must be provided as a string of tag numbers, for example {"drop": "3-5,8"}.`,
			);
			expect(getPendingOps(db, sessionId)).toHaveLength(0);
		} finally {
			closeQuietly(db);
		}
	});

	it("queues a drop for a known active tag", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-1";
		seedTags(db, sessionId, [
			{ tagNumber: 1, messageId: "m1" },
			{ tagNumber: 2, messageId: "m2" },
			{ tagNumber: 3, messageId: "m3" },
		]);

		const { isError, text } = await callDrop({
			db,
			sessionId,
			drop: "2",
		});
		expect(isError).toBe(false);
		expect(text).toBe("1 tag stamped.");

		const ops = getPendingOps(db, sessionId);
		expect(ops).toHaveLength(1);
		expect(ops[0].operation).toBe("drop");
		expect(ops[0].tagId).toBe(2);
	});

	it("skips ctx_reduce stamps while still queueing sibling tags", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-self-stamp";
		seedTags(db, sessionId, [
			{ tagNumber: 41, messageId: "m41" },
			{ tagNumber: 42, messageId: "m42" },
		]);
		db.prepare(
			"UPDATE tags SET type = 'tool', tool_name = 'ctx_reduce' WHERE session_id = ? AND tag_number = 41",
		).run(sessionId);
		db.prepare(
			"UPDATE tags SET type = 'tool', tool_name = 'read' WHERE session_id = ? AND tag_number = 42",
		).run(sessionId);

		try {
			const { isError, text } = await callDrop({
				db,
				sessionId,
				drop: "41,42",
				floor: 0,
			});

			expect(isError).toBe(false);
			expect(text).toBe("1 tag stamped.");
			expect(getPendingOps(db, sessionId).map((op) => op.tagId)).toEqual([42]);
			const selfOnly = await callDrop({ db, sessionId, drop: "41", floor: 0 });
			expect(selfOnly.text).toBe(
				"Nothing stamped: ctx_reduce calls are cleaned up automatically.",
			);
		} finally {
			closeQuietly(db);
		}
	});

	it("orders mixed outcomes as free drop, protected hold, then ctx_reduce self-stamp", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-mixed-outcomes";
		try {
			for (const [number, name] of [
				[1, "custom"],
				[2, "ctx_reduce"],
				[3, "bash"],
			] as const)
				insertTag(db, sessionId, `call-${number}`, "tool", 4, number, 0, name);
			// Large later results keep token-window protection separate from the per-tool hold being tested.
			for (const number of [100, 101, 102])
				insertTag(
					db,
					sessionId,
					`pad-${number}`,
					"tool",
					32000,
					number,
					0,
					"bash",
					0,
					null,
					null,
					{ tokenCount: 8000, inputTokenCount: 0, reasoningTokenCount: 0 },
				);
			const result = await callDrop({
				db,
				sessionId,
				drop: "2,1,3",
				floor: 0,
				protectedTools: { custom: 1 },
			});
			expect(result.text).toBe("2 tags stamped.");
			expect(
				getPendingOps(db, sessionId)
					.map((op) => op.tagId)
					.sort(),
			).toEqual([1, 3]);
		} finally {
			closeQuietly(db);
		}
	});

	it("parses comma + dash ranges (3-5,7,9 → [3,4,5,7,9])", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-range";
		seedTags(
			db,
			sessionId,
			[3, 4, 5, 7, 9].map((n) => ({ tagNumber: n, messageId: `m${n}` })),
		);

		const { isError } = await callDrop({
			db,
			sessionId,
			drop: "3-5,7,9",
		});
		expect(isError).toBe(false);

		const ops = getPendingOps(db, sessionId);
		const dropped = ops
			.filter((op) => op.operation === "drop")
			.map((op) => op.tagId)
			.sort((a, b) => a - b);
		expect(dropped).toEqual([3, 4, 5, 7, 9]);
	});

	it("rejects unknown tag IDs with a clear error", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-unknown";
		seedTags(db, sessionId, [{ tagNumber: 1, messageId: "m1" }]);

		const { isError, text } = await callDrop({
			db,
			sessionId,
			drop: "1,42",
		});
		expect(isError).toBe(true);
		expect(text).toContain("Unknown tag");
		expect(text).toContain("§42§");

		// Nothing was queued — fail-closed semantics.
		expect(getPendingOps(db, sessionId)).toHaveLength(0);
	});

	it("rejects compaction-survivor tags with conflict error", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-compacted";
		seedTags(db, sessionId, [
			{ tagNumber: 1, messageId: "m1", status: "compacted" },
			{ tagNumber: 2, messageId: "m2" },
		]);

		const { isError, text } = await callDrop({
			db,
			sessionId,
			drop: "1,2",
		});
		expect(isError).toBe(true);
		expect(text).toContain("from before compaction");
		expect(getPendingOps(db, sessionId)).toHaveLength(0);
	});

	it("acknowledges an inert whitespace tag without queueing it", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-inert";
		seedTags(db, sessionId, [{ tagNumber: 7, messageId: "assistant:p0" }]);
		db.prepare("UPDATE tags SET type = 'message' WHERE session_id = ?").run(
			sessionId,
		);
		markWhitespaceAssistantTagInert(db, sessionId, 7, "assistant:p0");

		const { isError, text } = await callDrop({ db, sessionId, drop: "7" });

		expect(isError).toBe(false);
		expect(text).toContain("§7§ is provider framing, nothing to reclaim");
		expect(getPendingOps(db, sessionId)).toEqual([]);
	});

	it("skips inert whitespace inside a range while queueing every live tag", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-inert-range";
		seedTags(db, sessionId, [
			{ tagNumber: 6, messageId: "m6" },
			{ tagNumber: 7, messageId: "assistant:p0" },
			{ tagNumber: 8, messageId: "m8" },
		]);
		db.prepare(
			"UPDATE tags SET type = 'message' WHERE session_id = ? AND tag_number = 7",
		).run(sessionId);
		markWhitespaceAssistantTagInert(db, sessionId, 7, "assistant:p0");

		const { isError, text } = await callDrop({ db, sessionId, drop: "6-8" });

		expect(isError).toBe(false);
		expect(text).toBe(
			"2 tags stamped. Skipped: §7§ is provider framing, nothing to reclaim.",
		);
		expect(getPendingOps(db, sessionId).map((op) => op.tagId)).toEqual([6, 8]);
	});

	it("treats already-dropped + already-queued IDs as idempotent (no error, no double-queue)", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-idem";
		seedTags(db, sessionId, [
			{ tagNumber: 1, messageId: "m1", status: "dropped" },
			{ tagNumber: 2, messageId: "m2" },
		]);
		queuePendingOp(db, sessionId, 2, "drop", Date.now());

		const { isError, text } = await callDrop({
			db,
			sessionId,
			drop: "1,2",
		});
		expect(isError).toBe(false);
		expect(text).toBe("2 tags stamped.");

		// Still exactly one pending op — no duplicate.
		const ops = getPendingOps(db, sessionId);
		expect(ops).toHaveLength(1);
		expect(ops[0].tagId).toBe(2);
		const alreadyQueued = await callDrop({ db, sessionId, drop: "2" });
		expect(alreadyQueued.text).toBe("1 tag stamped.");
	});

	it("counts protected-tag drops without listing their ids", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-protected";
		// 5 active tags. With protectedTags=2, the most recent 2 (tags 4 & 5)
		// are protected — drops of those land as deferred.
		seedTags(db, sessionId, [
			{ tagNumber: 1, messageId: "m1" },
			{ tagNumber: 2, messageId: "m2" },
			{ tagNumber: 3, messageId: "m3" },
			{ tagNumber: 4, messageId: "m4" },
			{ tagNumber: 5, messageId: "m5" },
		]);

		const { isError, text } = await callDrop({
			db,
			sessionId,
			drop: "1,4",
			protectedTags: 2,
		});
		expect(isError).toBe(false);
		expect(text).toBe("2 tags stamped.");
	});

	it("rejects empty or missing drop string", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-empty";
		seedTags(db, sessionId, [{ tagNumber: 1, messageId: "m1" }]);

		const tool = createCtxReduceTool({ db, protectedTags: 0 });
		const result = await tool.execute(
			"call-1",
			{},
			new AbortController().signal,
			undefined,
			fakeContext(sessionId) as never,
		);
		expect(result.isError).toBe(true);
		expect((result.content[0] as { text: string }).text).toBe(
			`Error: 'drop' must be provided as a string of tag numbers, for example {"drop": "3-5,8"}.`,
		);
	});

	it("derives protectedSet from shared protection window for tool tags", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-window";
		try {
			for (let i = 1; i <= 5; i++) {
				insertTag(db, sessionId, `m${i}`, "tool", 4000, i);
				updateTagTokenCount(db, sessionId, i, 4000);
			}
			// Floor 16,000 with 5 tags each 4,000:
			// Tags 5 (4k), 4 (8k), 3 (12k), 2 (16k) are protected -> protectedSet {2, 3, 4, 5}.
			// Tag 1 is not protected.
			const { isError, text } = await callDrop({
				db,
				sessionId,
				drop: "1,4",
				floor: 16_000,
			});
			expect(isError).toBe(false);
			expect(text).toBe("2 tags stamped.");
		} finally {
			closeQuietly(db);
		}
	});

	it("applies empty-window behavior (F8): empty protectedSet, drops are immediate", async () => {
		const db = createTestDb();
		const sessionId = "ses-reduce-f8";
		try {
			// Variant (b): non-tool tags, 0 tool tags
			for (let i = 1; i <= 3; i++) {
				insertTag(db, sessionId, `m${i}`, "message", 500, i);
			}
			const { isError, text } = await callDrop({
				db,
				sessionId,
				drop: "1,2",
				floor: 16_000,
			});
			expect(isError).toBe(false);
			expect(text).toBe("2 tags stamped.");
		} finally {
			closeQuietly(db);
		}
	});
});
