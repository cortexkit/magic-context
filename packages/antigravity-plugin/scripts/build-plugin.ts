/**
 * Build script for `@cortexkit/antigravity-magic-context`.
 *
 * 1. Bundles `mcp-server.ts`, `hook-runner.ts`, `historian-worker.ts`, the
 *    shared local-embedding worker scripts, and the self-contained MCP App
 *    sidebar (`sidebar.html`) into `dist/`.
 * 2. Stages a self-contained Antigravity plugin bundle in `dist/plugin/`
 *    (ready to install into `~/.gemini/config/plugins/magic-context/` and pass
 *    `agy plugin validate --strict`).
 */

import {
	chmodSync,
	cpSync,
	existsSync,
	mkdirSync,
	readFileSync,
	rmSync,
	statSync,
	writeFileSync,
} from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const pkgRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const repoRoot = resolve(pkgRoot, "..", "..");
const distDir = join(pkgRoot, "dist");
const pluginSrcDir = join(pkgRoot, "plugin");
const stagedPluginDir = join(distDir, "plugin");
const stagedDistDir = join(stagedPluginDir, "dist");

async function runCmd(cmd: string[], cwd: string): Promise<void> {
	const proc = Bun.spawn(cmd, {
		cwd,
		stdout: "inherit",
		stderr: "inherit",
	});
	const exitCode = await proc.exited;
	if (exitCode !== 0) {
		throw new Error(`Command failed (${exitCode}): ${cmd.join(" ")}`);
	}
}

const MAX_SIDEBAR_HTML_BYTES = 10 * 1024 * 1024;

async function buildSidebarHtml(): Promise<void> {
	const entry = join(pkgRoot, "src", "sidebar-app", "main.ts");
	const cssPath = join(pkgRoot, "src", "sidebar-app", "styles.css");
	const templatePath = join(pkgRoot, "src", "sidebar-app", "index.html");

	const result = await Bun.build({
		entrypoints: [entry],
		target: "browser",
		format: "esm",
		minify: true,
	});
	if (!result.success || result.outputs.length === 0) {
		const logs = result.logs.map((entryLog) => entryLog.message).join("\n");
		throw new Error(`[antigravity-plugin] failed to bundle sidebar app: ${logs}`);
	}
	const jsText = (await result.outputs[0]!.text()).replace(/<\/script/gi, "<\\/script");
	const cssText = readFileSync(cssPath, "utf8").replace(/<\/style/gi, "<\\/style");
	const template = readFileSync(templatePath, "utf8");
	const html = template
		.replace("/*__INLINE_STYLES__*/", () => cssText)
		.replace("/*__INLINE_SCRIPT__*/", () => jsText);

	const outPath = join(distDir, "sidebar.html");
	const stagedPath = join(stagedDistDir, "sidebar.html");
	writeFileSync(outPath, html, "utf8");
	writeFileSync(stagedPath, html, "utf8");

	if (!existsSync(outPath) || !existsSync(stagedPath)) {
		throw new Error("[antigravity-plugin] sidebar.html was not written");
	}
	const size = statSync(outPath).size;
	if (size === 0) {
		throw new Error("[antigravity-plugin] sidebar.html is empty");
	}
	if (size >= MAX_SIDEBAR_HTML_BYTES) {
		throw new Error(
			`[antigravity-plugin] sidebar.html is too large (${size} bytes >= 10 MiB limit)`,
		);
	}
	console.log(`[antigravity-plugin] bundled sidebar.html (${size} bytes)`);
}

async function main(): Promise<void> {
	rmSync(distDir, { recursive: true, force: true });
	mkdirSync(distDir, { recursive: true });

	// Build browser/wasm transformer helpers matching packages/pi-plugin so local
	// Xenova/all-MiniLM-L6-v2 embeddings work identically inside Bun/Node.
	await runCmd(
		[
			"bun",
			"build",
			"../plugin/src/features/magic-context/memory/transformers-web-entry.ts",
			"--outfile",
			"dist/transformers-web.js",
			"--target",
			"browser",
			"--format",
			"esm",
			"--external",
			"onnxruntime-web",
		],
		pkgRoot,
	);

	await runCmd(
		["bun", "../plugin/scripts/build-transformers-node-wasm.ts", "dist"],
		pkgRoot,
	);

	await runCmd(
		[
			"bun",
			"build",
			"src/mcp-server.ts",
			"src/hook-runner.ts",
			"src/historian-worker.ts",
			"../plugin/src/features/magic-context/memory/embedding-worker.ts",
			"../plugin/src/features/magic-context/memory/embedding-worker-process.ts",
			"../plugin/src/features/magic-context/migration-worker.ts",
			"../plugin/src/hooks/magic-context/auto-search-worker.ts",
			"../plugin/src/features/magic-context/chunk-embedding-write-worker.ts",
			"--outdir",
			"dist",
			"--entry-naming",
			"[name].[ext]",
			"--target",
			"bun",
			"--format",
			"esm",
			"--splitting",
			"--external",
			"onnxruntime-node",
			"--external",
			"onnxruntime-web",
			"--external",
			"sharp",
			"--external",
			"bun:ffi",
			"--external",
			"bun:sqlite",
			"--external",
			"node:sqlite",
		],
		pkgRoot,
	);

	// Stage the complete Antigravity plugin directory at dist/plugin/.
	mkdirSync(stagedPluginDir, { recursive: true });
	cpSync(pluginSrcDir, stagedPluginDir, { recursive: true });
	mkdirSync(stagedDistDir, { recursive: true });

	// Copy built JS artifacts into dist/plugin/dist/
	for (const entry of new Bun.Glob("*.js").scanSync({ cwd: distDir })) {
		cpSync(join(distDir, entry), join(stagedDistDir, entry));
	}

	// Bundle and stage the self-contained MCP App sidebar HTML.
	await buildSidebarHtml();

	// Ensure wrapper scripts and JS entrypoints are executable.
	for (const script of [
		join(stagedPluginDir, "scripts", "run-hook.sh"),
		join(stagedPluginDir, "scripts", "run-mcp.sh"),
		join(stagedDistDir, "hook-runner.js"),
		join(stagedDistDir, "mcp-server.js"),
		join(stagedDistDir, "historian-worker.js"),
	]) {
		if (existsSync(script)) chmodSync(script, 0o755);
	}

	// Copy runtime node_modules needed by external native/onnx packages if present
	const rootNodeModules = join(repoRoot, "node_modules");
	const pluginNodeModules = join(stagedPluginDir, "node_modules");
	for (const dep of ["onnxruntime-web", "onnxruntime-node", "sharp"]) {
		const srcDep = join(rootNodeModules, dep);
		if (existsSync(srcDep)) {
			mkdirSync(pluginNodeModules, { recursive: true });
			cpSync(srcDep, join(pluginNodeModules, dep), { recursive: true, dereference: true });
		}
	}

	console.log(`[antigravity-plugin] built bundle at ${stagedPluginDir}`);
}

await main();
