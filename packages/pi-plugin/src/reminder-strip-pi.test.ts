import { afterEach, expect, spyOn, test } from "bun:test";
import { runMigrations } from "@magic-context/core/features/magic-context/migrations";
import {
	encodePiContentDecision,
	freezePiContentDecision,
	getPiContentDecisions,
	PI_CONTENT_DECISION_LIMIT,
} from "@magic-context/core/features/magic-context/pi-content-decisions";
import { initializeDatabase } from "@magic-context/core/features/magic-context/storage-db";
import { getTagsBySession } from "@magic-context/core/features/magic-context/storage-tags";
import { Database } from "@magic-context/core/shared/sqlite";
import { replayPiReminderStrips } from "./reminder-strip-pi";

const databases: Database[] = [];
afterEach(() => {
	for (const db of databases.splice(0)) db.close();
});

function setup(
	content: string,
	source = content,
	type: "message" | "tool" = "message",
) {
	const db = new Database(":memory:");
	databases.push(db);
	initializeDatabase(db);
	runMigrations(db);
	db.prepare(
		"INSERT INTO tags(session_id, message_id, tag_number, type, status, byte_size) VALUES('session','m:p0',1,?,'active',100)",
	).run(type);
	// Only text parts keep a stored source.
	if (type === "message")
		db.prepare(
			"INSERT INTO source_contents(session_id,tag_id,content,created_at) VALUES('session',1,?,1)",
		).run(source);
	const activeTags = getTagsBySession(db, "session");
	let served = content;
	const args = {
		db,
		sessionId: "session",
		activeTags,
		targets: new Map([
			[
				1,
				{
					getContent: () => served,
					setContent: (value: string) => {
						served = value;
					},
				},
			],
		]),
		legacyReminderTagNumbers: new Set<number>(),
		cacheBusting: false,
		highestTagBeforePass: 0,
		mayRestoreToolResults: false,
	};
	return {
		args,
		served: () => served,
		/** The host hands every pass the original text again. */
		hostRebuilds: () => {
			served = content;
		},
	};
}

test("ordinary defer reminder replay does not read source bodies or freeze decisions", () => {
	const { args, served } = setup("ordinary user instruction");
	const prepare = spyOn(args.db, "prepare");
	try {
		replayPiReminderStrips(args);
		expect(
			prepare.mock.calls.filter(([sql]) =>
				sql.includes("FROM source_contents"),
			),
		).toHaveLength(0);
		expect(served()).toBe("ordinary user instruction");
		expect(getPiContentDecisions(args.db, "session").size).toBe(0);
	} finally {
		prepare.mockRestore();
	}
});

test("legacy stripped defer projections preserve exact bytes without freezing", () => {
	const { args, served } = setup(
		"§1§ words <SYSTEM-REMINDER>noise</SYSTEM-REMINDER>",
		"words",
	);
	replayPiReminderStrips(args);
	expect(served()).toBe("§1§ words");
	expect(getPiContentDecisions(args.db, "session").size).toBe(0);
});

test("a bust still freezes temporal-only legacy sources with no removable projection", () => {
	const { args, served } = setup("ordinary user instruction", "<!-- +5m -->");
	replayPiReminderStrips({ ...args, cacheBusting: true });
	expect(served()).toBe("ordinary user instruction");
	expect(
		getPiContentDecisions(args.db, "session").has(
			encodePiContentDecision("reminder-strip", "m:p0"),
		),
	).toBe(true);
});

test("frozen reminders replay byte-identically without querying sources", () => {
	const { args, served } = setup(
		"§1§ words <system-reminder>noise</system-reminder>",
	);
	expect(
		freezePiContentDecision(args.db, "session", "reminder-strip", "m:p0"),
	).toBe(true);
	const prepare = spyOn(args.db, "prepare");
	try {
		replayPiReminderStrips(args);
		expect(served()).toBe("§1§ words");
		expect(
			prepare.mock.calls.filter(([sql]) =>
				sql.includes("FROM source_contents"),
			),
		).toHaveLength(0);
	} finally {
		prepare.mockRestore();
	}
});

const REMINDER_RESULT = "§1§ <system-reminder>noise</system-reminder>";
const cutoffs = (db: Database) =>
	[...getPiContentDecisions(db, "session")].filter((entry) =>
		entry.includes("tool-reminder-cutoff"),
	);

test("a reminder-only tool result this pass tagged is whole, and one tagged before keeps the emptied bytes until a rebuild", () => {
	const fresh = setup(REMINDER_RESULT, undefined, "tool");
	replayPiReminderStrips(fresh.args);
	expect(fresh.served()).toBe(REMINDER_RESULT);

	const older = setup(REMINDER_RESULT, undefined, "tool");
	const restored: boolean[] = [];
	const args = {
		...older.args,
		highestTagBeforePass: 1,
		onReminderResultSentWhole: (_: unknown, was: boolean) => restored.push(was),
	};
	replayPiReminderStrips(args);
	expect(older.served()).toBe("§1§");
	expect(restored).toEqual([]);

	const rebuilt = setup(REMINDER_RESULT, undefined, "tool");
	replayPiReminderStrips({
		...args,
		db: rebuilt.args.db,
		targets: rebuilt.args.targets,
		cacheBusting: true,
		mayRestoreToolResults: true,
	});
	expect(rebuilt.served()).toBe(REMINDER_RESULT);
	expect(restored).toEqual([true]);
});

test("the cutoff is written once per change and only for a session with such a result", () => {
	const mixed = setup("§1§ words <system-reminder>noise</system-reminder>");
	const { args, hostRebuilds } = setup(REMINDER_RESULT, undefined, "tool");
	replayPiReminderStrips({ ...mixed.args, highestTagBeforePass: 7 });
	expect(cutoffs(mixed.args.db)).toEqual([]);
	for (const highestTagBeforePass of [7, 9]) {
		hostRebuilds();
		replayPiReminderStrips({ ...args, highestTagBeforePass });
	}
	expect(cutoffs(args.db)).toEqual([
		encodePiContentDecision("tool-reminder-cutoff", "7"),
	]);
	hostRebuilds();
	replayPiReminderStrips({ ...args, mayRestoreToolResults: true });
	const transaction = spyOn(args.db, "transaction");
	try {
		hostRebuilds();
		replayPiReminderStrips({ ...args, mayRestoreToolResults: true });
		expect(transaction).not.toHaveBeenCalled();
	} finally {
		transaction.mockRestore();
	}
	expect(cutoffs(args.db)).toEqual([
		encodePiContentDecision("tool-reminder-cutoff", "7"),
		encodePiContentDecision("tool-reminder-cutoff", "0"),
	]);
});

test("a full ledger still takes the cutoff, and a later decision keeps it", () => {
	const { args } = setup(REMINDER_RESULT, undefined, "tool");
	freezePiContentDecision(args.db, "session", "reminder-strip", "m:p0");
	args.db
		.prepare(
			"UPDATE session_meta SET merged_reasoning_stripped_ids = ? WHERE session_id = 'session'",
		)
		.run(
			JSON.stringify(
				Array.from({ length: PI_CONTENT_DECISION_LIMIT }, (_, index) =>
					encodePiContentDecision("tag-identity-repair-once", `id-${index}`),
				),
			),
		);
	replayPiReminderStrips({ ...args, highestTagBeforePass: 7 });
	expect(cutoffs(args.db)).toHaveLength(1);
	freezePiContentDecision(args.db, "session", "tag-identity-recurring", "x");
	expect(cutoffs(args.db)).toHaveLength(1);
});
