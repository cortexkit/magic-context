import { afterEach, expect, it } from "bun:test";
import { join } from "node:path";
import {
	getTagsByNumbers,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import { applyPendingOperations } from "@magic-context/core/hooks/magic-context/apply-operations";
import { createSqliteTurnDatabase } from "@magic-context/core/shared/sqlite";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	arc,
	argsOf,
	fixture,
	INPUT,
	type Message,
	router,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { reconcilePiDropBranches, trackPiDropLeaf } from "./drop-branches-pi";
import { userMessage } from "./test-utils.test";

afterEach(runCleanups);

it("accepted limit: keeps real arguments when another connection restores and drops a flushed tag before the next pass", async () => {
	const sid = "flush-branch-restore-redrop";
	const { dir, cleanup } = createTestTempDir("mc-flush-branch-");
	const path = join(dir, "context.db");
	const history = [
		userMessage("run", 1) as Message,
		...arc(),
		userMessage("continue", 4) as Message,
	];
	try {
		const f = fixture(sid, history, router, {}, false, path);
		await f.pass(10);
		const n = f.tag().tagNumber;
		trackPiDropLeaf(f.db, sid, "abandoned-leaf");
		queuePendingOp(f.db, sid, n, "drop");
		await f.flush();
		expect(f.tag()).toMatchObject({ status: "dropped", dropMode: "full" });

		const other = createSqliteTurnDatabase(path);
		try {
			const branch = new Set(["entry-1", "entry-2", "entry-3", "entry-4"]);
			expect(reconcilePiDropBranches(other, sid, branch, true)).toBe(1);
			expect(getTagsByNumbers(other, sid, [n])[0]).toMatchObject({
				status: "active",
				dropMode: "full",
			});
			trackPiDropLeaf(other, sid, "entry-4");
			queuePendingOp(other, sid, n, "drop");
			// An ordinary pass cannot choose whether to keep real arguments for a
			// call that is absent from the request.
			applyPendingOperations(sid, other, new Map(), new Set());
			expect(getTagsByNumbers(other, sid, [n])[0]).toMatchObject({
				status: "dropped",
				dropMode: "full",
			});
		} finally {
			other.close();
		}
		const next = await f.pass(10);
		expect(argsOf(next)).toEqual({ code: INPUT });
		expect(f.tag().dropMode).toBe("skeleton_real");
	} finally {
		runCleanups();
		cleanup();
	}
});
