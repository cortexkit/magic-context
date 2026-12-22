import { expect, test } from "bun:test";
import {
	guardSqliteTransformPass,
	withSqliteTransformPass,
} from "@magic-context/core/shared/sqlite";
import { startSqliteRetryClock } from "../../plugin/src/shared/sqlite-busy-test-support";
import { PiContextBudget, PiContextDeadlineError } from "./pi-context-budget";
import { createTestDb } from "./test-utils.test";

test("one monotonic budget charges preparation before writer admission and reserves recovery", () => {
	let now = 0;
	const budget = new PiContextBudget(0, () => now);
	expect(budget.writerAllowance()).toBe(16500);
	now = 5000;
	expect(budget.writerAllowance()).toBe(14000);
	now = 21000;
	expect(() => budget.assert()).toThrow(PiContextDeadlineError);
	expect(() => budget.assertOutcome()).not.toThrow();
	now = 25000;
	expect(() => budget.assertOutcome()).toThrow(PiContextDeadlineError);
});

test("hydration uses remaining pass clocks with the completion reserve, not a two second cap", () => {
	let now = 0;
	const budget = new PiContextBudget(0, () => now);
	expect(budget.hydrationAllowance()).toBe(19000);
	now = 5000;
	expect(budget.hydrationAllowance()).toBe(14000);
	now = 18800;
	expect(budget.hydrationAllowance()).toBe(200);
	now = 19100;
	expect(budget.hydrationAllowance()).toBe(0);
});

test("elapsed time fences a commit after an event-loop stall without a timer firing", () => {
	const db = createTestDb();
	let now = 0;
	const budget = new PiContextBudget(0, () => now);
	try {
		expect(() =>
			withSqliteTransformPass(() => {
				guardSqliteTransformPass({
					assert: budget.assert,
					remainingMs: () => budget.remainingWork(),
				});
				db.transaction(() => {
					db.prepare("INSERT INTO session_meta (session_id) VALUES (?)").run(
						"stalled",
					);
					now = 32000;
				})();
			}),
		).toThrow(PiContextDeadlineError);
		expect(
			db.prepare("SELECT * FROM session_meta WHERE session_id='stalled'").get(),
		).toBeNull();
	} finally {
		db.close();
	}
});

test("only a completed managed result survives ownership change for decision attribution", () => {
	let now = 0;
	const budget = new PiContextBudget(0, () => now);
	budget.assertOwner = () => {
		throw new Error("superseded");
	};
	expect(() => budget.assertDecisionPublication()).toThrow("superseded");
	budget.completed = true;
	expect(() => budget.assertDecisionPublication()).not.toThrow();
	// The row is resolved by the next pass, often well after this pass's
	// outcome window; a result that completed inside the window keeps it.
	now = 30000;
	expect(() => budget.assertDecisionPublication()).not.toThrow();
	// A refused dispatch abandons the pass: its request never went out.
	budget.abandoned = true;
	expect(() => budget.assertDecisionPublication()).toThrow(
		PiContextDeadlineError,
	);
});

test("an unfinished pass cannot publish its decision once its outcome deadline passes", () => {
	let now = 0;
	const budget = new PiContextBudget(0, () => now);
	expect(() => budget.assertDecisionPublication()).not.toThrow();
	now = 25000;
	expect(() => budget.assertDecisionPublication()).toThrow(
		PiContextDeadlineError,
	);
});

test("mandatory publication consumes the completion reserve but cannot outlive the outcome deadline", () => {
	const db = createTestDb();
	let now = 22000;
	const budget = new PiContextBudget(0, () => now);
	try {
		expect(() => budget.assert()).toThrow(PiContextDeadlineError);
		withSqliteTransformPass(() => {
			guardSqliteTransformPass({
				assert: budget.assertOutcome,
				remainingMs: () => 25000 - now,
			});
			db.prepare(
				"INSERT INTO session_meta (session_id) VALUES ('completed')",
			).run();
			now = 25000;
			expect(() =>
				db
					.prepare("INSERT INTO session_meta (session_id) VALUES ('late')")
					.run(),
			).toThrow(PiContextDeadlineError);
		});
		expect(db.prepare("SELECT session_id FROM session_meta").all()).toEqual([
			{ session_id: "completed" },
		]);
	} finally {
		db.close();
	}
});

test("time inside a host call is not charged, but the diagnostic reports it", () => {
	let now = 0;
	const budget = new PiContextBudget(0, () => now);
	now = 85;
	budget.runHostCall(() => {
		now += 88_990;
	});
	expect(budget.elapsed()).toBe(89_075);
	expect(budget.charged()).toBe(85);
	expect(() => budget.assert()).not.toThrow();
	expect(budget.workDeadline()).toBe(21_000 + 88_990);
	expect(budget.diagnostic()).toBe(
		"stage=entry elapsed=89075ms (host compaction 88990ms) recovery=not attempted",
	);
	// The pass's own work still counts.
	now += 24_915;
	expect(() => budget.assertOutcome()).toThrow(PiContextDeadlineError);
});

test("a failing host call is not charged either", () => {
	let now = 0;
	const budget = new PiContextBudget(0, () => now);
	expect(() =>
		budget.runHostCall(() => {
			now += 40_000;
			throw new Error("host failed");
		}),
	).toThrow("host failed");
	expect(budget.charged()).toBe(0);
	expect(budget.mayWait).toBe(false);
});

test("waiting ends with a host call past 15 s, and before that it is bounded by real time", () => {
	let now = 0;
	const budget = new PiContextBudget(0, () => now);
	budget.runHostCall(() => {
		now += 14_000;
	});
	expect(budget.mayWait).toBe(true);
	expect(budget.remainingWork()).toBe(21_000);
	// The host's own limit runs in real time, so a wait must too.
	expect(budget.remainingWait()).toBe(7_000);
	budget.runHostCall(() => {
		now += 1_001;
	});
	expect(budget.mayWait).toBe(false);
	expect(budget.remainingWait()).toBe(0);
	// Without a host call nothing changes, however late it is.
	now = 20_000;
	const plain = new PiContextBudget(0, () => now);
	expect(plain.mayWait).toBe(true);
	expect(plain.remainingWait()).toBe(plain.remainingWork());
});

test("a deadline timer set before a host call allows for its duration", async () => {
	const clock = startSqliteRetryClock();
	try {
		const budget = new PiContextBudget();
		const work = Promise.withResolvers<string>();
		const pending = budget.waitMandatory(work.promise);
		let settled = false;
		void pending
			.catch(() => {})
			.finally(() => {
				settled = true;
			});
		budget.runHostCall(() => clock.elapse(26_000));
		await clock.advance(0);
		await new Promise<void>((done) => setImmediate(done));
		expect(settled).toBe(false);
		await clock.advance(25_000);
		await expect(pending).rejects.toBeInstanceOf(PiContextDeadlineError);
	} finally {
		clock.restore();
	}
});
