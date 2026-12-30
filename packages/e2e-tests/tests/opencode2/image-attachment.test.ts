import { expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import { parseProcessedImageMarkers } from "../../../plugin/src/features/magic-context/storage-meta-persisted";
import { estimateTokens } from "../../../plugin/src/hooks/magic-context/read-session-formatting";
import { largePngBase64 } from "../../../plugin/src/v2/hooks/__tests__/large-png.fixture";
import { IMAGE_REMOVED_NOTICE } from "../../../plugin/src/v2/hooks/image-budget";
import {
	hostMediaAsset,
	rememberHostMedia,
	resetHostMediaForTests,
} from "../../../plugin/src/v2/fold/host-media";
import { gaDatabasePath, V2StoreReader } from "../../../plugin/src/v2/store-reader";
import {
	inspectOpenFiles,
	isolation,
	readPluginLog,
	spawnOpencode2,
	waitForPluginActive,
} from "../../src/opencode2-runner/spawn";
import { openTestDb } from "../../src/test-db";

// A 1x1 PNG. Attached the way the TUI and the HTTP API attach images: as a
// `files` entry on the prompt, once inline (a pasted image) and once by file URI.
const PNG_BASE64 =
	"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

const exactSchemaRoot = process.env.MC_E2E_OPENCODE2_AI_ROOT;
test.skipIf(!exactSchemaRoot)("a text-only host draft can rebuild a byte-identical PNG media part", async () => {
	// Use the selected CLI's matching schema, not the workspace's pinned older copy.
	const dist = join(exactSchemaRoot!, "node_modules/@opencode/ai/dist");
	const { Message } = await import(join(dist, "schema/messages.js"));
	const { Media } = await import(join(dist, "media.js"));
	resetHostMediaForTests();
	try {
		rememberHostMedia([
			Message.make({ role: "user", content: [{ type: "text", text: "no image yet" }] }),
		]);
		const media = hostMediaAsset(PNG_BASE64, "image/png");
		expect(media).toBeInstanceOf(Media.Asset);
		expect(JSON.stringify({ type: "media", media })).toBe(
			JSON.stringify({ type: "media", media: Media.base64(PNG_BASE64, "image/png") }),
		);
	} finally {
		resetHostMediaForTests();
	}
});

type Row = { type?: string; outcome?: string };

const version = process.env.MC_E2E_OPENCODE2_VERSION;

for (const mode of [
	"invalid-short",
	"invalid-warm-fit",
	"valid-short",
	"alias-to-xai-host-only",
	"alias-to-xai",
	"alias-from-xai-host-only",
	"alias-from-xai",
] as const) {
	test.skipIf(!["2.4.6", "2.5.0", "2.5.1", "2.6.0", "2.6.3", "2.6.4", "2.6.5", "2.6.6", "2.6.7", "2.7.0"].some((checked) => checked === version))(
		`host budget probe: ${mode}`,
		async () => {
			const fixture = isolation();
			const plugin = join(fixture.root, "image-budget-fixture");
			mkdirSync(plugin);
			const asset = join(plugin, "large.base64");
			const modelProbe = join(plugin, "hook-model.json");
			const marker = "Review the attachment now";
			const valid = mode === "valid-short";
			const aliasToXai = mode.startsWith("alias-to-xai");
			const aliasFromXai = mode.startsWith("alias-from-xai");
			const runtimeProvider = aliasToXai ? "xai" : aliasFromXai ? "openai" : undefined;
			const providerID = aliasFromXai ? "xai" : "openai";
			const includeMagicContext = !mode.endsWith("-host-only");
			const overWindow = valid || (aliasFromXai && includeMagicContext);
			if (valid) writeFileSync(asset, largePngBase64());
			writeFileSync(join(plugin, "server.js"), `
				import { readFileSync, writeFileSync } from "node:fs";
				export default { id: "image-budget-fixture", async setup(context) {
					const canonical = ${JSON.stringify(runtimeProvider)};
					if (canonical) await context.model.transform((editor) => {
						editor.update(${JSON.stringify(providerID)}, "mock-model", (model) => { model.canonical = canonical; });
					});
					await context.session.hook("context", async (draft) => {
						if (!draft.messages.at(-1)?.content.some((part) => part.text?.startsWith(${JSON.stringify(marker)}))) return;
						const catalog = (await context.model.list()).data.find((row) => row.id === draft.model.id && row.providerID === draft.model.providerID);
						writeFileSync(${JSON.stringify(modelProbe)}, JSON.stringify({ model: draft.model, canonical: catalog?.canonical, modelID: catalog?.modelID, package: catalog?.package }));
						const older = draft.messages.find((row) => row.content.some((part) => part.type === "media"));
						const pixel = older?.content.find((part) => part.type === "media");
						if (!pixel) throw new Error("The warm draft lost its seed PNG");
						const Asset = pixel.media.constructor;
						// A PDF labelled as an image is rejected on every route; a GIF
						// is rejected before budgeting only when the runtime provider is xAI.
						const data = ${valid} ? readFileSync(${JSON.stringify(asset)}, "utf8") : (canonical ? "R0lGODlh" : "JVBERi0xLjcg") + "A".repeat(26 * 1024 * 1024);
						const image = () => ({ type: "media", media: new Asset({ source: { type: "base64", data, mediaType: canonical ? "image/gif" : "image/png" } }) });
						older.content.push(...Array.from({ length: 550 }, () => ({ ...pixel })), image(), ...(${valid} ? [image()] : []));
					});
				} };
			`);
			const host = await spawnOpencode2({
				existingIsolation: fixture,
				prePlugin: plugin,
				includeMagicContext,
				providerID,
				...(aliasFromXai ? {
					providerCatalog: (baseURL: string) => ({
						xai: {
							package: "@opencode/ai/providers/openai-compatible",
							settings: { baseURL, apiKey: "mock-key" },
							models: {
								"mock-model": {
									name: "Alias witness",
									modalities: { input: ["text", "image"], output: ["text"] },
									limit: { context: 20_000, output: 1024 },
								},
							},
						},
					}),
				} : {}),
				visionModel: true,
				compactionAuto: false,
				modelContextLimit: 20_000,
				modelOutputLimit: 1024,
				mockResponse: { text: "ok", usage: { input_tokens: 10_000, output_tokens: 20 } },
				magicContextConfig: {
					execute_threshold_percentage: 90,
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
				const session = await client.session.create({
					location: { directory: host.cwd },
					model: { providerID, id: "mock-model" },
				});
				if (includeMagicContext) await waitForPluginActive(client, host.cwd);
				const databases = inspectOpenFiles(host.pid!, host.root, host.env).filter((path) => /\.db(?:-wal|-shm)?$/.test(path));
				expect(databases.length).toBeGreaterThan(0);
				expect(databases.every((path) => path.startsWith(`${host.root}/`))).toBe(true);
				await client.session.prompt({
					sessionID: session.id,
					text: "Start with a seed PNG",
					files: [{ uri: `data:image/png;base64,${PNG_BASE64}`, name: "seed.png" }],
				});
				await client.session.wait({ sessionID: session.id });
				// Padding the second prompt triggers the warm-request size check by bytes
				// without adding enough tokens to make the provider request oversized.
				await client.session.prompt({
					sessionID: session.id,
					text: marker + (mode === "invalid-warm-fit" ? "." + " ".repeat(30_000) + " Please respond." : "."),
				});
				await client.session.wait({ sessionID: session.id });
				const listed = (await client.message.list({ sessionID: session.id })) as { data: Row[] };
				const outcome = listed.data.find((row) => row.type === "idle")?.outcome;
				const primary = host.mock.requests().map((entry) => JSON.stringify(entry.body)).filter((body) => body.includes(marker));
				const removals = primary[0]?.match(/was removed to reduce the request size/g)?.length;
				const { model: hookModel, canonical, modelID, package: modelPackage } = JSON.parse(readFileSync(modelProbe, "utf8"));
				expect(hookModel).not.toHaveProperty("limit");
				if (runtimeProvider) {
					expect(hookModel.providerID).toBe(providerID);
					expect(canonical).toBe(runtimeProvider);
					expect(typeof modelID).toBe("string");
					expect(typeof modelPackage).toBe("string");
				}
				console.log({ mode, outcome, primary: primary.length, removals, noticeTokens: removals === undefined ? undefined : removals * estimateTokens(IMAGE_REMOVED_NOTICE), model: hookModel, canonical });
				if (overWindow) {
					expect(outcome).toBe("interrupted");
					expect(primary).toHaveLength(0);
					expect(readPluginLog(host.env)).toContain("arm=image-budget-over-window");
				} else {
					expect(outcome).toBe("succeeded");
					expect(primary).toHaveLength(1);
					if (aliasFromXai) {
						expect(primary[0]).not.toContain("this model does not support image/gif input");
						expect(primary[0]).toContain(IMAGE_REMOVED_NOTICE);
					} else {
						expect(primary[0]).toContain(aliasToXai ? "this model does not support image/gif input" : "unsupported image format: application/pdf");
						expect(primary[0]).not.toContain(IMAGE_REMOVED_NOTICE);
					}
				}
			} finally {
				await host.stop();
			}
		},
		120_000,
	);
}

test.skipIf(!["2.4.5", "2.4.6", "2.5.0", "2.5.1", "2.6.0", "2.6.3", "2.6.4", "2.6.5", "2.6.6", "2.6.7", "2.7.0"].some((checked) => checked === version))(
	"the exact host image budget can make a five-image turn fit after Magic Context's hook",
	async () => {
		const fixture = isolation();
		const plugin = join(fixture.root, "image-budget-fixture");
		mkdirSync(plugin);
		const marker = "Count the five large PNGs in this request";
		const images = Array.from({ length: 5 }, (_, i) => join(plugin, `${i}.base64`));
		const digest = (data: string) => createHash("sha256").update(data).digest("hex");
		let newestImage = "";
		for (const [i, path] of images.entries()) {
			const data = largePngBase64(i);
			writeFileSync(path, data);
			if (i === 4) newestImage = digest(`data:image/png;base64,${data}`);
		}
		// Expand a small upload after OpenCode's upload resizing and deduplication.
		// Reuse the uploaded media's asset class so both hosts see the same five full PNGs.
		writeFileSync(join(plugin, "server.js"), `
			import { readFileSync } from "node:fs";
			export default { id: "image-budget-fixture", async setup(context) {
				await context.session.hook("context", (draft) => {
					const message = draft.messages.find((row) => row.content.some((part) => part.text === ${JSON.stringify(marker)}));
					const at = message?.content.findIndex((part) => part.type === "media");
					if (at === undefined || at < 0) return;
					const Asset = message.content[at].media.constructor;
					message.content.splice(at, 1, ...${JSON.stringify(images)}.map((path, i) => ({
						type: "media", filename: "large-" + i + ".png",
						media: new Asset({ source: { type: "base64", data: readFileSync(path, "utf8"), mediaType: "image/png" } }),
					})));
				});
			} };
		`);
		const host = await spawnOpencode2({
			existingIsolation: fixture,
			prePlugin: plugin,
			visionModel: true,
			compactionAuto: false,
			modelContextLimit: 20_000,
			modelOutputLimit: 1_024,
			magicContextConfig: {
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
			const session = await client.session.create({
				location: { directory: host.cwd },
				model: { providerID: "openai", id: "mock-model" },
			});
			await client.session.prompt({
				sessionID: session.id,
				text: marker,
				files: [{ uri: `data:image/png;base64,${PNG_BASE64}`, name: "seed.png" }],
			});
			await client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(60_000) });
			const listed = (await client.message.list({ sessionID: session.id })) as { data: Row[] };
			const outcome = listed.data.find((row) => row.type === "idle")?.outcome;
			type InputPart = { type?: string; text?: string; image_url?: string };
			const primary = host.mock.requests().flatMap(({ body }) => {
				if (body.model !== "mock-model" || !Array.isArray(body.input)) return [];
				const parts = body.input.flatMap((item: { content?: InputPart[] }) =>
					Array.isArray(item.content) ? item.content : [],
				);
				return parts.some((part) => part.text?.includes(marker)) ? [parts] : [];
			});
			const log = readFileSync(fixture.env.MAGIC_CONTEXT_LOG_PATH!, "utf8");
			if (version === "2.4.5") {
				expect(outcome).toBe("interrupted");
				expect(primary).toHaveLength(0);
				expect(log).toContain("(MC-H06)");
			} else {
				expect(outcome).toBe("succeeded");
				expect(primary).toHaveLength(1);
				const parts = primary[0]!;
				expect(parts.filter((part) => part.type === "input_image").map((part) => digest(part.image_url ?? ""))).toEqual([newestImage]);
				expect(parts.filter((part) => part.text === IMAGE_REMOVED_NOTICE)).toHaveLength(4);
				expect(log).not.toContain("(MC-H06)");
			}
		} finally {
			await host.stop();
		}
	},
	120_000,
);

for (const attach of ["inline", "file-uri"] as const) {
	test(`image attachment (${attach}) and the turns after it reach the provider with Magic Context loaded`, async () => {
		const host = await spawnOpencode2({
			magicContextConfig: {
				historian: { disable: true },
				dreamer: { disable: true },
				memory: { enabled: false },
			},
			mockResponse: { text: "ok", usage: { input_tokens: 100, output_tokens: 20 } },
		});
		try {
			const client = OpenCode.make({
				baseUrl: host.url,
				headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
			});
			const session = await client.session.create({
				location: { directory: host.cwd },
				model: { providerID: "openai", id: "mock-model" },
			});
			await waitForPluginActive(client, host.cwd);
			const png = join(host.cwd, "pixel.png");
			writeFileSync(png, Buffer.from(PNG_BASE64, "base64"));
			const uri =
				attach === "inline" ? `data:image/png;base64,${PNG_BASE64}` : `file://${png}`;

			const prompts = ["what is in this image?", "and now?", "one more turn"];
			for (const [turn, text] of prompts.entries()) {
				const before = host.mock.requests().length;
				await client.session.prompt({
					sessionID: session.id,
					text,
					...(turn === 0 ? { files: [{ uri, name: "pixel.png" }] } : {}),
				});
				await client.session.wait(
					{ sessionID: session.id },
					{ signal: AbortSignal.timeout(60_000) },
				);
				// session.wait resolves on idle whether the turn succeeded or not, so read
				// the idle row the host wrote for this turn. On OpenCode 2.0.15 a malformed
				// attachment fails inside the host's own request preparation with "Schema
				// validation failed", before any provider request is made.
				const listed = (await client.message.list({ sessionID: session.id })) as {
					data: Row[];
				};
				const idle = listed.data.find((row) => row.type === "idle");
				const failure = host
					.stderr()
					.split("\n")
					.find((line) => line.includes("Schema validation failed"))
					?.slice(0, 300);
				expect({ turn, outcome: idle?.outcome, failure }).toEqual({
					turn,
					outcome: "succeeded",
					failure: undefined,
				});
				const turnRequests = host.mock
					.requests()
					.slice(before)
					.map((request) => JSON.stringify(request.body));
				// The host's title generation also sends the first prompt, through its own
				// title model; only the session model's requests carry the conversation.
				const primary = turnRequests.filter(
					(body) => body.includes('"model":"mock-model"') && body.includes(text),
				);
				expect(primary.length).toBeGreaterThan(0);
				// The image stays in the conversation the provider sees on every turn.
				expect(primary.every((body) => body.includes(PNG_BASE64))).toBe(true);
			}
		} finally {
			await host.stop();
		}
	}, 180_000);
}

// After the host folds the session into a compaction checkpoint, it no longer serves the
// rows before the checkpoint; Magic Context restores them from the host's store itself.
// Compare the provider's rendering before and after the restore. A fresh process
// has not seen an asset; older hosts expose its schema, and newer hosts can make
// the asset after the hook. Neither change may alter the image seen by the provider.
type Body = { input?: unknown[] };
const attachmentElements = (body: Body) => {
	const item = (body.input ?? []).find((entry) => JSON.stringify(entry).includes("IMAGE-TURN")) as
		| { content?: unknown[] }
		| undefined;
	return JSON.stringify(
		(item?.content ?? []).filter((part) => !JSON.stringify(part).includes("IMAGE-TURN")),
	).replace(/§\d+§ /g, "");
};

const prefixDigest = (input: unknown[]) =>
	createHash("sha256").update(JSON.stringify(input)).digest("hex");

const restoreCases = [
	{ arm: "same-process", metadata: false },
	{ arm: "same-process", metadata: true },
	{ arm: "after-restart", metadata: false },
	{ arm: "after-restart", metadata: true },
	{ arm: "restart-and-learn", metadata: false },
	{ arm: "restart-and-learn", metadata: false, stripped: true },
] as const;
for (const scenario of restoreCases) {
	const { arm, metadata } = scenario;
	const stripped = "stripped" in scenario;
	test(`an image restored from before a host compaction checkpoint reaches the provider byte-identical (${arm}, ${metadata ? "metadata" : stripped ? "strip replay" : "plain prompts"})`, async () => {
		const fixture = isolation();
		const logPath = join(fixture.root, "magic-context.log");
		fixture.env.MAGIC_CONTEXT_LOG_PATH = logPath;
		const options = {
			// A small window lets one reported high-usage turn make the host compact.
			modelContextLimit: 16_000,
			modelOutputLimit: 1024,
			extraConfig: { experimental: { media_blob: true } },
			magicContextConfig: {
				historian: { disable: true },
				dreamer: { disable: true },
				memory: { enabled: false },
			},
			mockResponse: { text: "ok", usage: { input_tokens: 100, output_tokens: 20 } },
		};
		let host = await spawnOpencode2({ ...options, existingIsolation: fixture });
		const mock = host.mock;
		const log = () => (existsSync(logPath) ? readFileSync(logPath, "utf8") : "");
		const trace = () => readFileSync(join(host.root, "llm-schema-guard.jsonl"), "utf8");
		const connect = () =>
			OpenCode.make({
				baseUrl: host.url,
				headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
			});
		try {
			let client = connect();
			const session = await client.session.create({
				location: { directory: host.cwd },
				model: { providerID: "openai", id: "mock-model" },
			});
			await waitForPluginActive(client, host.cwd);
			const turn = async (
				text: string,
				files?: Array<{ uri: string; name: string }>,
				withMetadata = metadata,
			) => {
				const before = mock.requests().length;
				await client.session.prompt({
					sessionID: session.id,
					text,
					...(files ? { files } : {}),
					...(withMetadata ? { metadata: { source: "automation" } } : {}),
				});
				await client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(60_000) });
				const listed = (await client.message.list({ sessionID: session.id })) as { data: Row[] };
				const failure = host
					.stderr()
					.split("\n")
					.find((line) => line.includes("Failed to drain Session"))
					?.slice(0, 300);
				expect({
					text,
					outcome: listed.data.find((row) => row.type === "idle")?.outcome,
					failure,
				}).toEqual({ text, outcome: "succeeded", failure: undefined });
				const bodies = mock
					.requests()
					.slice(before)
					.map((request) => request.body as Body)
					.filter((body) => {
						const json = JSON.stringify(body);
						return json.includes('"model":"mock-model"') && json.includes(text);
					});
				expect(bodies.length).toBeGreaterThan(0);
				return bodies;
			};

			const png = stripped ? largePngBase64(0, 8) : PNG_BASE64;
			const first = await turn("IMAGE-TURN what is in this image?", [
				{ uri: `data:image/png;base64,${png}`, name: "pixel.png" },
			]);
			expect(attachmentElements(first.at(-1)!)).toContain(png);
			if (stripped) {
				await turn("AGE-IMAGE");
				const db = openTestDb(join(host.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"));
				try {
					const tag = db.prepare("SELECT MAX(tag_number) AS n FROM tags WHERE session_id = ? AND type = 'message'").get(session.id) as { n: number };
					expect(tag.n).toBeGreaterThan(0);
					db.prepare("UPDATE tags SET status = 'dropped' WHERE session_id = ? AND tag_number = ?").run(session.id, tag.n);
					db.prepare("UPDATE session_meta SET cached_m0_system_hash = 'stale' WHERE session_id = ?").run(session.id);
				} finally {
					db.close();
				}
			}
			mock.setDefault({ text: "pressure answer", usage: { input_tokens: 15_000, output_tokens: 10 } });
			// The host's own rendering of the image row, before any checkpoint exists.
			const hostRendered = attachmentElements((await turn("PRESSURE-TURN")).at(-1)!);
			expect(hostRendered).toContain(stripped ? "[image stripped]" : png);
			if (Bun.semver.satisfies(host.version, ">=2.6.0"))
				expect(hostRendered).toContain("is also saved, read-only, at");
			mock.setDefault({ text: "ok", usage: { input_tokens: 100, output_tokens: 20 } });
			const after = [await turn("AFTER-FOLD-1", undefined, metadata || arm === "restart-and-learn")];
			const restart = async () => {
				await host.stopHost();
				host = await spawnOpencode2({
					...options,
					existingIsolation: { root: host.root, env: host.env, cwd: host.cwd },
					existingMock: { mock, baseURL: host.mockBaseURL },
				});
				client = connect();
				await waitForPluginActive(client, host.cwd);
			};
			const warmTrace = trace();
			expect(warmTrace).not.toContain(`URL ${session.id} `);
			if (arm !== "same-process") await restart();
			const beforeCold = trace().length;
			after.push(await turn("AFTER-FOLD-2", undefined, metadata || arm === "restart-and-learn"));
			const coldTrace = trace().slice(beforeCold);
			const usedDataURL = coldTrace.includes(`URL ${session.id} `);
			if (!stripped && arm !== "same-process" && (metadata || arm === "restart-and-learn") && Bun.semver.satisfies(host.version, ">=2.4.6")) {
				expect(usedDataURL).toBe(true);
			}
			if (arm === "restart-and-learn") {
				await restart();
				const beforeLearn = trace().length;
				after.push(await turn("TEACH-ASSET", [
					{ uri: `data:image/png;base64,${PNG_BASE64}`, name: "teacher.png" },
				], true));
				expect(trace().slice(beforeLearn)).not.toContain(`URL ${session.id} `);
				const steps = after.map((bodies) => bodies.at(-1)!.input!);
				for (const [index, previous] of steps.slice(0, -1).entries()) {
					const next = steps[index + 1];
					expect(next.length).toBeGreaterThan(previous.length);
					expect(JSON.stringify(next.slice(0, previous.length))).toBe(JSON.stringify(previous));
					if (process.env.MC_E2E_IMAGE_REPLAY_EVIDENCE === "1") {
						console.log("Image replay prefix", JSON.stringify({
							version: host.version, stripped, index, entries: previous.length,
							previous: prefixDigest(previous), next: prefixDigest(next.slice(0, previous.length)),
						}));
					}
				}
			}

			// Precondition: the host really checkpointed after the image row, so the image
			// row reaches the request only through Magic Context's restore.
			const reader = new V2StoreReader(gaDatabasePath(host.env.XDG_DATA_HOME!, "latest", host.env));
			try {
				const cut = reader.latestCompaction(session.id);
				expect(cut?.data.status).toBe("completed");
				const imageRow = reader
					.history(session.id)
					.find((row) => row.type === "user" && JSON.stringify(row.data).includes("IMAGE-TURN"));
				expect(reader.sequenceForId(session.id, imageRow!.id)!).toBeLessThan(cut!.seq);
				if (stripped) {
					const db = openTestDb(join(host.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"), { readonly: true });
					try {
						const state = db.query("SELECT processed_image_stripped_ids AS markers FROM session_meta WHERE session_id = ?")
							.get(session.id) as { markers: string } | null;
						expect(parseProcessedImageMarkers(state?.markers).get(imageRow!.id)).toBe("[image stripped]");
					} finally {
						db.close();
					}
				}
				if (Bun.semver.satisfies(host.version, ">=2.3.0")) {
					const [file] = imageRow!.data.files as Array<{ uri?: string }>;
					expect(file?.uri).toMatch(/^media:[0-9a-f]{64}$/);
				}
			} finally {
				reader.close();
			}
			for (const bodies of after)
				for (const body of bodies) expect(attachmentElements(body)).toBe(hostRendered);
			if (process.env.MC_E2E_IMAGE_REPLAY_EVIDENCE === "1") {
				console.log("Image replay body", JSON.stringify({
					version: host.version, arm, metadata, stripped, usedDataURL, original: hostRendered,
					restored: after.map((bodies) => attachmentElements(bodies.at(-1)!)),
				}));
			}
			expect(log()).not.toContain("attachment replaced by a note");
		} catch (error) {
			console.error(host.stderr().slice(-3000), log().slice(-6000));
			throw error;
		} finally {
			await host.stop();
		}
	}, 180_000);
}
