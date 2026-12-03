import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { type GroupInventorySource, inventoryProcessGroup } from "./spawn";

/** A scripted system: who is in the group, what lsof says per process, and each process's state afterwards. */
function scripted(
	members: [string, string][],
	lsof: Record<string, { status: number | null; stdout?: string; stderr?: string }>,
	after: Record<string, string | undefined> = {},
) {
	const asked: string[] = [];
	const source: GroupInventorySource = {
		members: () => members,
		lsof: (pid) => {
			asked.push(pid);
			const reply = lsof[pid] ?? { status: 1 };
			return { status: reply.status, stdout: reply.stdout ?? "", stderr: reply.stderr ?? "" };
		},
		state: (pid) => (pid in after ? after[pid] : members.find(([id]) => id === pid)?.[1]),
	};
	return { source, asked };
}

test("a member that exits between the process list and its lsof call is left out", () => {
	const { source, asked } = scripted(
		[["10", "S"], ["11", "R"]],
		{ "10": { status: 0, stdout: "p10\nf3u\nn/host.db\n" }, "11": { status: 1 } },
		{ "11": undefined },
	);
	expect(inventoryProcessGroup(10, "v1", source)).toBe("p10\nf3u\nn/host.db\n");
	expect(asked).toEqual(["10", "11"]);
});

test("an exited member its parent has not collected is never asked, however long it stays listed", () => {
	// The earlier harness asked lsof for the whole group at once and retried
	// three times; such a member made every try exit 1.
	const { source, asked } = scripted(
		[["10", "S"], ["12", "Z"]],
		{ "10": { status: 0, stdout: "p10\nf3u\nn/host.db" } },
	);
	expect(inventoryProcessGroup(10, "v1", source)).toBe("p10\nf3u\nn/host.db\n");
	expect(asked).toEqual(["10"]);
});

test("a member that exits during its lsof call and is not yet collected is left out", () => {
	const { source } = scripted(
		[["10", "S"], ["13", "R"]],
		{ "10": { status: 0, stdout: "p10\n" }, "13": { status: 1 } },
		{ "13": "Z+" },
	);
	expect(inventoryProcessGroup(10, "v2", source)).toBe("p10\n");
});

test("a running process that lsof cannot read is an error, not a gap", () => {
	const { source } = scripted(
		[["10", "S"], ["14", "S"]],
		{ "10": { status: 0, stdout: "p10\n" }, "14": { status: 1, stderr: "permission denied" } },
	);
	expect(() => inventoryProcessGroup(10, "v2", source)).toThrow(
		"Cannot inspect v2 open files of process 14: permission denied",
	);
});

test("a group with no running process, before or during the inventory, is an error", () => {
	expect(() => inventoryProcessGroup(10, "v1", scripted([], {}).source)).toThrow(
		"v1 process group disappeared before fd inspection",
	);
	expect(() => inventoryProcessGroup(10, "v1", scripted([["12", "Z"]], {}).source)).toThrow(
		"v1 process group disappeared before fd inspection",
	);
	const exited = scripted([["10", "S"]], { "10": { status: 1 } }, { "10": undefined });
	expect(() => inventoryProcessGroup(10, "v1", exited.source)).toThrow(
		"v1 process group exited during fd inspection",
	);
});

test("both process-group inventories ask per process: neither calls lsof for the whole group", () => {
	// The OpenCode 1 conversion lane once called lsof directly for every id at
	// once and failed a run when one member had exited.
	for (const file of ["spawn.ts", "conversion-lane.ts"]) {
		const source = readFileSync(join(import.meta.dir, file), "utf8");
		expect(source).toContain("inventoryProcessGroup(pid, ");
		expect(source).not.toContain('pids.join(",")');
	}
});
