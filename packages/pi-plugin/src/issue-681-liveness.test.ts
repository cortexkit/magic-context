import { afterAll, beforeAll, expect, test } from "bun:test";
import { readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import ts from "typescript";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";

let directory: string;
let sourcePath: string;

beforeAll(async () => {
	directory = createTestTempDirFromPath(join(tmpdir(), "pi-context-liveness-"));
	sourcePath = join(directory, "guards.js");
	const transpiler = new Bun.Transpiler({ loader: "ts", target: "node" });
	const sources = await Promise.all(
		[
			"pi-context-budget.ts",
			"omp-request-kind.ts",
			"pi-dispatch-chain.ts",
			"pi-context-refusal.ts",
		].map((file) => readFile(new URL(file, import.meta.url), "utf8")),
	);
	// The actual tracker participates in the lifetime of a context pass.
	sources.unshift(
		...(await Promise.all(
			[
				"../../plugin/src/shared/bounded-session-map.ts",
				"../../plugin/src/hooks/magic-context/provider-refusal-count.ts",
			].map((file) => readFile(new URL(file, import.meta.url), "utf8")),
		)),
	);
	// Exercise the real reference-only evidence and session-cache factories in
	// a private scope, without colliding with the other concatenated modules.
	const foreignSource = (
		await readFile(
			new URL("pi-foreign-session-index.ts", import.meta.url),
			"utf8",
		)
	)
		.replace(/^import\b[\s\S]*?;\n/gm, "")
		.replace(/^export /gm, "");
	sources.unshift(`const { createPiForeignSessionIndex, piForeignEvidence, piProtectPreparedRows } = (() => {
${foreignSource}
return { createPiForeignSessionIndex, piForeignEvidence, piProtectPreparedRows };
})();`);
	const handlerSource = await readFile(
		new URL("context-handler.ts", import.meta.url),
		"utf8",
	);
	const sqliteSource = await readFile(
		new URL("../../plugin/src/shared/sqlite.ts", import.meta.url),
		"utf8",
	);
	const sqlite = ts.createSourceFile(
		"sqlite.ts",
		sqliteSource,
		ts.ScriptTarget.Latest,
		true,
	);
	const leaseNames = new Set([
		"NativeWaitLease",
		"nativeWaitScope",
		"releaseNativeWaitLease",
		"withSqliteTurnDeadline",
	]);
	const leaseDeclarations = sqlite.statements.filter((node) =>
		(ts.isFunctionDeclaration(node) || ts.isInterfaceDeclaration(node)) &&
		node.name
			? leaseNames.has(node.name.text)
			: ts.isVariableStatement(node) &&
				node.declarationList.declarations.some(
					(declaration) =>
						ts.isIdentifier(declaration.name) &&
						leaseNames.has(declaration.name.text),
				),
	);
	expect(leaseDeclarations).toHaveLength(leaseNames.size);
	// The host/storage stubs skip SQL, but the real native-budget lease still
	// participates in request retention. Exercise its actual lifetime helpers.
	sources.unshift(...leaseDeclarations.map((node) => node.getText(sqlite)));
	// An Oh My Pi side turn runs the whole handler inside the request-only
	// calibration scope, an AsyncLocalStorage store. Use the real scope and its
	// model-key canonicalization, so the runner measures what that store keeps.
	sources.unshift(
		...(await declarationsOf(
			"../../plugin/src/shared/harness-provider-map.ts",
			[
				"PI_TO_CANONICAL_PROVIDER",
				"remapProviderPrefix",
				"piModelRefToCanonical",
			],
		)),
		...(await declarationsOf(
			"../../plugin/src/features/magic-context/session-decision-calibration.ts",
			[
				"requestOnlyCalibrationScope",
				"canonicalRequestModelKey",
				"runWithRequestOnlyCalibration",
			],
		)),
		// Keep the real counting scope in the lifetime test. The no-session
		// exit measures no tokens, so it never opens or writes a sidecar.
		...(await declarationsOf(
			"../../plugin/src/features/magic-context/token-count-sidecar.ts",
			[
				"MAX_SESSIONS",
				"countsByPath",
				"passScope",
				"hashString",
				"sidecarPath",
				"withTokenCountSidecar",
				"finishTokenCountSidecar",
			],
		)),
	);
	sources.push(
		await readFile(
			new URL(
				"../../plugin/src/hooks/magic-context/transform-stage-logger.ts",
				import.meta.url,
			),
			"utf8",
		),
	);
	const handler = ts.createSourceFile(
		"context-handler.ts",
		handlerSource,
		ts.ScriptTarget.Latest,
		true,
	);
	const names = new Set([
		"createPiContextGenerationGuard",
		"registerPiContextHandler",
		"resolvePiContextModelKey",
	]);
	const functions = handler.statements.filter(
		(node) =>
			ts.isFunctionDeclaration(node) && node.name && names.has(node.name.text),
	);
	expect(functions).toHaveLength(names.size);
	// Execute the entire real handler, not a copy of its guard. Host/storage
	// stubs take its no-session exit after it has installed the generation guard.
	sources.push(
		"const contextPassGeneration = new Map<string, symbol>();",
		...functions.map((node) => node.getText(handler)),
	);
	await writeFile(
		sourcePath,
		transpiler
			.transformSync(
				sources
					.join("\n")
					.replace(/^import\b[\s\S]*?;\n/gm, "")
					// Joined modules already contain the declarations behind re-exports.
					.replace(/^export \{[^}]*\} from [^\n]+;\n/gm, ""),
			)
			.replace(/^export /gm, ""),
	);
});

afterAll(async () => {
	if (directory) await rm(directory, { recursive: true, force: true });
});

/** The source text of the named top-level functions and variables of a file. */
async function declarationsOf(
	path: string,
	names: readonly string[],
): Promise<string[]> {
	const file = ts.createSourceFile(
		path,
		await readFile(new URL(path, import.meta.url), "utf8"),
		ts.ScriptTarget.Latest,
		true,
	);
	const wanted = new Set(names);
	const found = file.statements.filter((node) =>
		ts.isFunctionDeclaration(node)
			? node.name !== undefined && wanted.has(node.name.text)
			: ts.isVariableStatement(node) &&
				node.declarationList.declarations.some(
					(declaration) =>
						ts.isIdentifier(declaration.name) &&
						wanted.has(declaration.name.text),
				),
	);
	expect(found).toHaveLength(wanted.size);
	return found.map((node) => node.getText(file));
}

interface Checkpoint {
	requests: number;
	retained_events: number;
	retained_historical_events: number;
	retained_budgets: number;
	retained_snapshots: number;
	retained_historical_frozen_requests: number;
	retained_scopes: number;
}

interface LivenessResult {
	runtime: string;
	checkpoints: Checkpoint[];
	retained_after_cleanup: number;
}

async function run(
	runtime: "Node" | "Bun",
	mode: "native" | "omp" | "side" | "retained-guards" | "frozen-requests",
): Promise<LivenessResult> {
	const runner = new URL(
		"__tests__/issue-681-liveness-runner.mjs",
		import.meta.url,
	).pathname;
	const subprocess = Bun.spawn(
		[
			...(runtime === "Node" ? ["node", "--expose-gc"] : [process.execPath]),
			runner,
			sourcePath,
			mode,
		],
		{ stdout: "pipe", stderr: "pipe", windowsHide: true },
	);
	const [stdout, stderr, exit] = await Promise.all([
		new Response(subprocess.stdout).text(),
		new Response(subprocess.stderr).text(),
		subprocess.exited,
	]);
	expect(stderr).toBe("");
	expect(exit).toBe(0);
	const result = JSON.parse(stdout) as LivenessResult;
	console.log(`${runtime} ${mode}: ${stdout.trim()}`);
	expect(result.checkpoints.map((point) => point.requests)).toEqual([
		32, 64, 96,
	]);
	expect(result.retained_after_cleanup).toBe(0);
	return result;
}

for (const runtime of ["Node", "Bun"] as const) {
	for (const mode of ["native", "omp", "side"] as const) {
		test(`${mode} completed events are collectable (${runtime})`, async () => {
			const result = await run(runtime, mode);
			for (const point of result.checkpoints) {
				expect(point.retained_events).toBeLessThanOrEqual(1);
				expect(point.retained_historical_events).toBe(0);
				if (mode !== "side") continue;
				// A side turn runs inside the request-only calibration scope. Neither
				// the scope nor anything the turn left behind may keep its budget,
				// snapshots or scope alive beyond the latest turn.
				expect(point.retained_budgets).toBeLessThanOrEqual(1);
				expect(point.retained_snapshots).toBe(0);
				expect(point.retained_scopes).toBeLessThanOrEqual(1);
			}
		});
	}
	test(`native completed budgets are collectable (${runtime})`, async () => {
		const result = await run(runtime, "native");
		for (const point of result.checkpoints)
			expect(point.retained_budgets).toBeLessThanOrEqual(1);
	});
	test(`retained completed guards do not retain request events (${runtime})`, async () => {
		const result = await run(runtime, "retained-guards");
		for (const point of result.checkpoints)
			expect(point.retained_events).toBe(0);
	});
	test(`ended OMP operations release conversation snapshots (${runtime})`, async () => {
		const result = await run(runtime, "omp");
		for (const point of result.checkpoints)
			expect(point.retained_snapshots).toBe(0);
	});
}

test("Pi releases superseded frozen refusal requests", async () => {
	const result = await run("Node", "frozen-requests");
	for (const point of result.checkpoints)
		expect(point.retained_historical_frozen_requests).toBe(0);
});
