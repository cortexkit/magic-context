import { expect, test } from "bun:test";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import { largePngBase64 } from "../../../plugin/src/v2/hooks/__tests__/large-png.fixture";
import { IMAGE_REMOVED_NOTICE } from "../../../plugin/src/v2/hooks/image-budget";
import { openTestDb } from "../../src/test-db";
import {
	inspectOpenFiles,
	isolation,
	spawnOpencode2,
	waitForPluginActive,
} from "../../src/opencode2-runner/spawn";

type Item = { type?: string; call_id?: string; output?: unknown };
type Body = { model?: string; input?: Item[] };

const version = process.env.MC_E2E_OPENCODE2_VERSION;
const WORKER = "IMAGE-REFUSAL-WORKER";
const STEPS = 3;

// OpenCode 2.4.6+ replaces the oldest images of a request that holds more than
// 25 MiB of them. Magic Context then counts the request itself, because the size
// the provider last reported or refused may still hold those images. A subagent
// has no recovery step that raises its low usage reading after a refusal, so its
// next request was planned from that reading and kept all of its old tool output,
// only to be refused again.
//
// Real host, real subagent (started with the host's own `subagent` tool), three
// reads whose results carry a large image each, a stale usage reading of 100
// tokens, and a provider that refuses the fourth request for its size.
test.skipIf(!["2.4.6", "2.5.0", "2.5.1", "2.6.0", "2.6.3", "2.6.4", "2.6.5", "2.6.6", "2.6.7"].some((checked) => checked === version))(
	"a subagent whose images the host replaced drops its old tool output right after a size refusal",
	async () => {
		const fixture = isolation();
		const plugin = join(fixture.root, "image-refusal-fixture");
		mkdirSync(plugin);
		const image = join(plugin, "image.base64");
		writeFileSync(image, largePngBase64(0, 1915));
		writeFileSync(join(plugin, "server.js"), `
			import { readFileSync } from "node:fs";
			const uri = "data:image/png;base64," + readFileSync(${JSON.stringify(image)}, "utf8");
			export default { id: "image-refusal-fixture", async setup(context) {
				await context.agent.transform((editor) => editor.update("image-worker", (agent) => {
					agent.mode = "subagent";
					agent.hidden = false;
					agent.description = "Reads the reports";
					agent.system = ${JSON.stringify(WORKER)};
					agent.permissions = [{ action: "*", resource: "*", effect: "allow" }];
				}));
				await context.agent.reload();
				// Every report the worker reads also shows a screenshot.
				await context.session.hook("context", (draft) => {
					for (const message of draft.messages)
						for (const part of message.content) {
							if (part.type !== "tool-result" || part.name !== "read") continue;
							const value = part.result.type === "content" ? part.result.value : [{ type: "text", text: String(part.result.value) }];
							part.result = { type: "content", value: [...value, { type: "file", mime: "image/png", uri }] };
						}
				});
			} };
		`);
		const host = await spawnOpencode2({
			existingIsolation: fixture,
			prePlugin: plugin,
			visionModel: true,
			compactionAuto: false,
			modelContextLimit: 80_000,
			modelOutputLimit: 1_024,
			magicContextConfig: {
				execute_threshold_percentage: 65,
				historian: { disable: true },
				dreamer: { disable: true },
				memory: { enabled: false },
			},
		});
		try {
			const client = OpenCode.make({
				baseUrl: host.url,
				headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
			});
			await waitForPluginActive(client, host.cwd);
			const databases = inspectOpenFiles(host.pid!, host.root, host.env).filter((path) => /\.db(?:-wal|-shm)?$/.test(path));
			expect(databases.length).toBeGreaterThan(0);
			expect(databases.every((path) => path.startsWith(`${host.root}/`))).toBe(true);
			console.log(`host ${host.version} pid ${host.pid} open databases: ${JSON.stringify(databases)}`);

			const reports = Array.from({ length: STEPS }, (_, n) => join(host.cwd, `report-${n}.txt`));
			for (const [n, path] of reports.entries())
				writeFileSync(path, `REPORT-${n} ${"the build passed again. ".repeat(12)}\n`.repeat(120));
			const usage = { input_tokens: 100, output_tokens: 10 };
			const call = (id: string, name: string, args: unknown) => ({
				openaiOutput: [{ type: "function_call", id: `fc_${id}`, call_id: id, name, arguments: JSON.stringify(args) }],
				usage,
			});
			let launched = false;
			let steps = 0;
			let refused = 0;
			const worker: Body[] = [];
			host.mock.addMatcher((body) => {
				if (body.model !== "mock-model") return { text: "Fixture title", usage };
				const text = JSON.stringify(body);
				if (!text.includes(WORKER)) {
					if (launched || !text.includes("LAUNCH-WORKER")) return null;
					launched = true;
					return call("launch", "subagent", { description: "Read reports", prompt: "Read every report.", agent: "image-worker" });
				}
				worker.push(body as Body);
				if (steps < STEPS) return call(`report_${steps}`, "read", { path: reports[steps++] });
				if (refused > 0) return { text: "All reports read.", usage };
				refused++;
				return {
					error: {
						status: 400,
						type: "invalid_request_error",
						message: "Your input exceeds the context window of this model. Please adjust your input and try again.",
					},
				};
			});
			host.mock.setDefault({ text: "ok", usage });

			const parent = await client.session.create({
				location: { directory: host.cwd },
				model: { providerID: "openai", id: "mock-model" },
			});
			await client.session.prompt({ sessionID: parent.id, text: "LAUNCH-WORKER" });
			await client.session.wait({ sessionID: parent.id }, { signal: AbortSignal.timeout(60_000) });
			const store = openTestDb(join(host.env.XDG_DATA_HOME!, "opencode", "opencode2.db"), { readonly: true });
			const child = store.query("SELECT id FROM session_v2 WHERE parent_id = ?").get(parent.id) as { id: string };
			store.close();
			await client.session.wait({ sessionID: child.id }, { signal: AbortSignal.timeout(60_000) });
			expect({ steps, refused, requests: worker.length }).toEqual({ steps: STEPS, refused: 1, requests: STEPS + 1 });

			await client.session.prompt({ sessionID: child.id, text: "Continue." });
			await client.session.wait({ sessionID: child.id }, { signal: AbortSignal.timeout(60_000) });

			const outputs = (body: Body) => {
				const items = (body.input ?? []).filter((item) => item.type === "function_call_output");
				const text = JSON.stringify(items);
				return {
					reports: reports.filter((_, n) => text.includes(`REPORT-${n} `)).length,
					images: text.split('"input_image"').length - 1,
					replaced: text.split(IMAGE_REMOVED_NOTICE).length - 1,
				};
			};
			const planner = host.pluginLog().split("\n").filter((line) => line.includes(child.id) && line.includes("emergency tiered drop"));
			console.log(JSON.stringify({ requests: worker.map((body) => ({ ...outputs(body), bytes: JSON.stringify(body).length })), planner }));
			// The refused request held every report, and the host had replaced older images in it.
			const before = outputs(worker[STEPS]!);
			expect(before.reports).toBe(STEPS);
			expect(before.replaced).toBeGreaterThan(0);
			expect(before.images).toBeGreaterThan(0);
			expect(worker).toHaveLength(STEPS + 2);
			expect(planner.join("\n")).toContain("provider size refusal");
			// The drop stops at its target, which depends on the size of the host's own
			// prompt, so the newest report may stay. The two older ones are gone.
			const after = outputs(worker[STEPS + 1]!);
			expect(after.reports).toBeLessThanOrEqual(1);
			expect(after.replaced).toBe(0);
		} catch (error) {
			console.error(host.stderr().slice(-3000), host.pluginLog().slice(-6000));
			throw error;
		} finally {
			await host.stop();
		}
	},
	180_000,
);
