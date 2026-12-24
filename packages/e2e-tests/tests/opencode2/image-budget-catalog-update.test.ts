import { expect, test } from "bun:test";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import { largePngBase64 } from "../../../plugin/src/v2/hooks/__tests__/large-png.fixture";
import { IMAGE_REMOVED_NOTICE } from "../../../plugin/src/v2/hooks/image-budget";
import {
	inspectOpenFiles,
	isolation,
	spawnOpencode2,
	waitForPluginActive,
} from "../../src/opencode2-runner/spawn";

// A 1x1 PNG, attached as a prompt file so the fixture plugin can reuse the host's media class.
const PNG_BASE64 =
	"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

type Row = { type?: string; outcome?: string };

const version = process.env.MC_E2E_OPENCODE2_VERSION;

// OpenCode 2 sends model.updated whenever its model list changes (a plugin's
// model.transform, a provider reload, the models.dev refresh). Magic Context then
// empties its copy of the host's image-input catalog. A turn whose five large PNGs
// fit only after the host replaces four of them must still be sized with that
// catalog when the event lands after Magic Context read it and before the final
// fit; otherwise its over-window final-fit check refuses the turn (logged as MC-H06)
// and the request never reaches the provider.
//
// The fixture plugin forces that order on the real host: it waits for Magic
// Context's "system prompt hash initialized" line for the turn's session (written
// after the pass read the catalog), then asks the host to rebuild its model list.
// Synchronous plugin logging keeps the log file in call order, so the test can
// check that the event reached the process before the final fit was logged.
test.skipIf(!["2.4.6", "2.5.0", "2.5.1", "2.6.0", "2.6.3", "2.6.4", "2.6.5", "2.6.6", "2.6.7"].some((checked) => checked === version))(
	"a model update between the catalog read and the final fit keeps the host image budget for a five-image turn",
	async () => {
		const fixture = isolation();
		fixture.env.MAGIC_CONTEXT_LOG_SYNC = "1";
		const logPath = fixture.env.MAGIC_CONTEXT_LOG_PATH!;
		const plugin = join(fixture.root, "image-budget-fixture");
		mkdirSync(plugin);
		const marker = "Count the five large PNGs in this request";
		const delivered = "image-budget-fixture: model.updated delivered after the catalog read";
		const images = Array.from({ length: 5 }, (_, i) => join(plugin, `${i}.base64`));
		for (const [i, path] of images.entries()) writeFileSync(path, largePngBase64(i));
		writeFileSync(join(plugin, "server.js"), `
			import { appendFileSync, existsSync, readFileSync, watch } from "node:fs";
			const logPath = ${JSON.stringify(logPath)};
			export default { id: "image-budget-fixture", async setup(context) {
				let armed = false;
				// Boot sends its own model.updated before any turn; only the event this
				// plugin asks for after the catalog read is recorded.
				(async () => {
					for await (const event of context.event.subscribe({ types: ["model.updated"] })) {
						if (!armed || event.type !== "model.updated") continue;
						armed = false;
						appendFileSync(logPath, "[" + new Date().toISOString() + "] " + ${JSON.stringify(delivered)} + "\\n");
					}
				})();
				await context.session.hook("context", (draft) => {
					const message = draft.messages.find((row) => row.content.some((part) => part.text === ${JSON.stringify(marker)}));
					const at = message?.content.findIndex((part) => part.type === "media");
					if (at === undefined || at < 0) return;
					const Asset = message.content[at].media.constructor;
					message.content.splice(at, 1, ...${JSON.stringify(images)}.map((path, i) => ({
						type: "media", filename: "large-" + i + ".png",
						media: new Asset({ source: { type: "base64", data: readFileSync(path, "utf8"), mediaType: "image/png" } }),
					})));
					const catalogRead = (line) => line.includes(draft.sessionID) && line.includes("system prompt hash initialized");
					let fired = false;
					const fire = () => {
						if (fired || !existsSync(logPath) || !readFileSync(logPath, "utf8").split("\\n").some(catalogRead)) return;
						fired = true;
						watcher.close();
						armed = true;
						// An unchanged model still rebuilds the host's list and sends model.updated.
						context.model.transform((editor) => editor.update("openai", "mock-model", () => {}));
					};
					const watcher = watch(${JSON.stringify(fixture.root)}, fire);
					fire();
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
			const databases = inspectOpenFiles(host.pid!, host.root, host.env).filter((path) => /\.db(?:-wal|-shm)?$/.test(path));
			expect(databases.length).toBeGreaterThan(0);
			expect(databases.every((path) => path.startsWith(`${host.root}/`))).toBe(true);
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
			type InputPart = { type?: string; text?: string };
			const primary = host.mock.requests().flatMap(({ body }) => {
				if (body.model !== "mock-model" || !Array.isArray(body.input)) return [];
				const parts = body.input.flatMap((item: { content?: InputPart[] }) =>
					Array.isArray(item.content) ? item.content : [],
				);
				return parts.some((part) => part.text?.includes(marker)) ? [parts] : [];
			});
			const lines = readFileSync(logPath, "utf8").split("\n");
			const sessionLine = (text: string) => lines.findIndex((line) => line.includes(session.id) && line.includes(text));
			const catalogRead = sessionLine("system prompt hash initialized");
			const event = lines.findIndex((line) => line.includes(delivered));
			const finalFit = Math.max(sessionLine("over-window first pass reduced"), sessionLine("over-window first pass not sent"));
			// The forced order: catalog read, then the event, then the final fit.
			expect({ catalogRead: catalogRead >= 0, eventAfterRead: event > catalogRead, finalFitAfterEvent: finalFit > event }).toEqual({
				catalogRead: true,
				eventAfterRead: true,
				finalFitAfterEvent: true,
			});
			expect({ outcome, mcH06: lines.some((line) => line.includes("(MC-H06)")) }).toEqual({ outcome: "succeeded", mcH06: false });
			expect(primary).toHaveLength(1);
			expect(primary[0]!.filter((part) => part.type === "input_image")).toHaveLength(1);
			expect(primary[0]!.filter((part) => part.text === IMAGE_REMOVED_NOTICE)).toHaveLength(4);
		} finally {
			await host.stop();
		}
	},
	120_000,
);
