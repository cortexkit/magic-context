import { afterEach, beforeEach, expect, it } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	archiveMemory,
	getMemoryById,
	getMemoryCount,
	insertMemory,
} from "@magic-context/core/features/magic-context/memory/storage-memory";
import { initializeDatabase } from "@magic-context/core/features/magic-context/storage-db";
import { Database } from "@magic-context/core/shared/sqlite";
import { beforeNextMemoryInsert } from "../../../plugin/src/features/magic-context/memory/memory-insert-race.test-support";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import { createTestDb, fakeContext } from "../test-utils.test";
import { createCtxMemoryTool } from "./ctx-memory";

const CONTENT = "The provider limits bulk calls.";

let root: string;
let db: ReturnType<typeof createTestDb>;
let other: Database;

beforeEach(() => {
	root = createTestTempDirFromPath(join(tmpdir(), "pi-memory-insert-race-"));
	const path = join(root, "context.db");
	db = createTestDb(path);
	other = new Database(path);
	initializeDatabase(other);
});

afterEach(() => {
	other.close();
	db.close();
	rmSync(root, { recursive: true, force: true });
});

function setup() {
	const ctx = fakeContext("ses-insert-race", root);
	const memory = {
		projectPath: resolveProjectIdentity(ctx.cwd),
		category: "PROJECT_RULES" as const,
		content: CONTENT,
	};
	const tool = createCtxMemoryTool({ db, embeddingEnabled: false });
	return {
		memory,
		execute: async (params: Parameters<typeof tool.execute>[1]) => {
			const result = await tool.execute(
				"call",
				params,
				ctx.signal,
				undefined,
				ctx as never,
			);
			const [text] = result.content;
			return { isError: result.isError, text: text?.text };
		},
	};
}

for (const status of ["active", "archived"] as const)
	it(`write: a memory another process stored (${status}) after the lookup is answered as existing`, async () => {
		const { memory, execute } = setup();
		let id = 0;
		const ran = beforeNextMemoryInsert(db, () => {
			id = insertMemory(other, memory).id;
			if (status === "archived") archiveMemory(other, id);
		});
		const result = await execute({
			action: "write",
			category: memory.category,
			content: CONTENT,
		});
		expect(ran()).toBe(true);
		expect(result).toEqual({
			isError: undefined,
			text: `Memory already exists [ID: ${id}] in PROJECT_RULES (seen count incremented).`,
		});
		expect(getMemoryCount(db, memory.projectPath)).toBe(1);
		expect(getMemoryById(db, id)).toMatchObject({ seenCount: 2, status });
	});

it("merge: a memory another process stored with the merged text refuses the merge", async () => {
	const { memory, execute } = setup();
	const sources = [
		"Bulk calls are limited.",
		"Limits apply to bulk calls.",
	].map((content) => insertMemory(db, { ...memory, content }).id);
	let id = 0;
	// The last moment another process can write: before this merge has the lock.
	const transaction = db.transaction.bind(db);
	db.transaction = ((body: () => unknown) => {
		if (id === 0) {
			id = insertMemory(other, memory).id;
			archiveMemory(other, id);
		}
		return transaction(body);
	}) as typeof db.transaction;
	const result = await execute({
		action: "merge",
		ids: sources,
		content: CONTENT,
		category: memory.category,
	});
	expect(id).toBeGreaterThan(0);
	expect(result).toEqual({
		isError: true,
		text: `Error: Memory content already exists as ID ${id}; update or archive existing duplicates instead.`,
	});
	// The other process's row keeps its counts, and the sources stay in use.
	expect(getMemoryById(db, id)).toMatchObject({
		seenCount: 1,
		status: "archived",
	});
	for (const source of sources)
		expect(getMemoryById(db, source)).toMatchObject({
			status: "active",
			supersededByMemoryId: null,
		});
});

it("update: a memory another process stored with the new text refuses the update", async () => {
	const { memory, execute } = setup();
	const updated = insertMemory(db, { ...memory, content: "Old text." }).id;
	let id = 0;
	// The last moment another process can write: before this update has the lock.
	const exec = db.exec.bind(db);
	db.exec = ((sql: string) => {
		if (sql === "BEGIN IMMEDIATE" && id === 0)
			id = insertMemory(other, memory).id;
		return exec(sql);
	}) as typeof db.exec;
	const result = await execute({
		action: "update",
		ids: [updated],
		content: CONTENT,
		category: memory.category,
	});
	expect(id).toBeGreaterThan(0);
	expect(result).toEqual({
		isError: true,
		text: `Error: Memory content already exists as ID ${id}; merge or archive duplicates instead.`,
	});
	expect(getMemoryById(db, updated)).toMatchObject({
		content: "Old text.",
		seenCount: 1,
		status: "active",
	});
	expect(getMemoryById(db, id)).toMatchObject({
		content: CONTENT,
		seenCount: 1,
		status: "active",
	});
});

it("update: a text that differs only in capitals from the memory's own is no duplicate", async () => {
	const { memory, execute } = setup();
	const { id } = insertMemory(db, {
		...memory,
		content: CONTENT.toLowerCase(),
	});
	const result = await execute({
		action: "update",
		ids: [id],
		content: CONTENT,
		category: memory.category,
	});
	expect(result.isError).toBeUndefined();
	expect(getMemoryById(db, id)?.content).toBe(CONTENT);
});
