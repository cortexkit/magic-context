import { expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import { gaDatabasePath, V2StoreReader } from "../../../plugin/src/v2/store-reader";
import { expectedOpenCode2Version } from "../../src/opencode2-runner/cli-resolution";
import {
	inspectOpenFiles,
	isolation,
	spawnOpencode2,
	waitForPluginActive,
} from "../../src/opencode2-runner/spawn";
import { openTestDb } from "../../src/test-db";

// With `experimental.media_blob: true` (OpenCode 2.3 onward) the host stores an attached
// image once in its blob store (on disk from 2.6), and the row keeps only `uri: "media:<sha256>"`
// with no `data`. Before rendering its own history the host reads each blob back by hash
// and turns the attachment into the inline form again; a hash with no blob becomes a
// text/plain attachment saying `[media unavailable: ...]`. A tool result's image file is
// stored the same way and becomes a `data:` URI again.
//
// After a host fold (OpenCode compacting its own history into a checkpoint) the rows
// before the checkpoint reach the request only through Magic
// Context's restore, which reads the raw rows. Restoring a reference without its bytes
// gave the host an asset with no payload, and the host failed every later prompt of the
// session with "undefined is not an object (evaluating 'e.source.data.length')".
// Each restored attachment must reach the provider exactly as the host itself
// rendered the same row before the fold, on every turn after it, in the same process
// and after a restart. OpenCode 2.0 and 2.1 have no such setting and keep attachments
// inline; the same steps must keep working there.

// A 1x1 PNG.
const PNG_BASE64 =
	"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
const CALL_ID = "call_read_blob_image";

type Row = { type?: string; outcome?: string };
type Item = { type?: string; call_id?: string; output?: unknown; content?: unknown[] };
type Body = { model?: string; input?: Item[] };
type StoredFile = { mime?: string; uri?: string; data?: string; source?: unknown; name?: string };

const version = expectedOpenCode2Version();
const hasMediaBlob = !version.startsWith("2.0.") && !version.startsWith("2.1.");
const hasDiskBlobs = Bun.semver.satisfies(version, ">=2.6.0");

// Magic Context prefixes text parts with a `§N§` tag; the attachment itself is compared.
const untagged = (value: string) => value.replace(/§\d+§ /g, "");

/** The image turn's parts other than its prompt text, as JSON. */
const attachmentElements = (body: Body) => {
	const item = (body.input ?? []).find((entry) => JSON.stringify(entry).includes("IMAGE-TURN"));
	return untagged(
		JSON.stringify(
			(item?.content ?? []).filter((part) => !JSON.stringify(part).includes("IMAGE-TURN")),
		),
	);
};

/** The image block of the read tool's result, as JSON. */
const toolImage = (body: Body) => {
	const output = (body.input ?? []).find(
		(item) => item.type === "function_call_output" && item.call_id === CALL_ID,
	)?.output;
	return JSON.stringify(
		Array.isArray(output)
			? output.filter((entry) => (entry as { type?: string }).type === "input_image")
			: output,
	);
};

// Scenarios:
// - attachment, tool-result: the image itself.
// - missing-blob: the blob row is gone before the fold; the host renders its own
//   "[media unavailable: ...]" text. On 2.6, Magic Context keeps the original label in that text slot.
// - deleted-after-read: the blob is deleted after the first restore. A restored row keeps
//   its rendering while its replay record is retained: later passes serve the rendering
//   of the first restore, so a pass that changes nothing sends the same bytes as the one
//   before it (the host itself never deletes a blob a live row refers to). A record that
//   is rebuilt (after a restart, or after eviction from the replay's memory budget) reads
//   the store as it is then; this test rebuilds it by restarting. The missing media
//   is no longer sent, and a 2.6 saved-file label from an earlier request stays frozen.
// - empty-image, empty-text-file, empty-directory: an empty payload (inline `data: ""`
//   for inline files, or a zero-byte blob for references) is a real attachment the host renders (an
//   empty image as `data:image/png;base64,` before 2.4.6 or the host's invalid-image
//   notice since 2.4.6, a folder as its "Attached directory" line). Restore must
//   reproduce the host's rendering, not substitute a Magic Context note.
type Scenario =
	| "attachment"
	| "missing-blob"
	| "deleted-after-read"
	| "tool-result"
	| "empty-image"
	| "empty-text-file"
	| "empty-directory";
const scenarios: Scenario[] = hasMediaBlob
	? [
			"attachment",
			"missing-blob",
			"deleted-after-read",
			"tool-result",
			"empty-image",
			"empty-text-file",
			"empty-directory",
		]
	: ["attachment", "tool-result", "empty-image", "empty-text-file", "empty-directory"];

/** The host's own stand-in for pixel.png once its blob is gone, as OpenCode 2.3.2 and 2.4.2 send it. */
const MISSING_PIXEL =
	'[{"type":"input_text","text":"\\n\\nAttached file: pixel.png\\n\\n[media unavailable: pixel.png (image/png)]"}]';

for (const scenario of scenarios) {
	const name =
		scenario === "deleted-after-read"
			? `a restored row keeps its rendering while its replay record is retained, and a rebuild after its blob was deleted ${hasDiskBlobs ? "keeps only the original label" : "sends the host's stand-in"}`
			: `a blob-backed ${scenario} restored after a host fold reaches the provider as the host renders it`;
	test(`${name} (OpenCode ${version})`, async () => {
		const fixture = isolation();
		const logPath = join(fixture.root, "magic-context.log");
		fixture.env.MAGIC_CONTEXT_LOG_PATH = logPath;
		const options = {
			// A small window lets one reported high-usage turn make the host compact.
			modelContextLimit: 16_000,
			modelOutputLimit: 1024,
			visionModel: true,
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
		const connect = () =>
			OpenCode.make({
				baseUrl: host.url,
				headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
			});
		const evidence: Record<string, unknown> = { version, scenario, root: fixture.root };
		try {
			let client = connect();
			const session = await client.session.create({
				location: { directory: host.cwd },
				model: { providerID: "openai", id: "mock-model" },
			});
			await waitForPluginActive(client, host.cwd);
			const png = join(host.cwd, "pixel.png");
			writeFileSync(png, Buffer.from(PNG_BASE64, "base64"));
			let issued = false;
			mock.addMatcher((body) => {
				if (issued || !JSON.stringify(body).includes("IMAGE-TURN read")) return null;
				if ((body as Body).model !== "mock-model") return null;
				issued = true;
				return {
					openaiOutput: [
						{
							type: "function_call",
							id: "fc_read_blob_image",
							call_id: CALL_ID,
							name: "read",
							arguments: JSON.stringify({ path: png }),
						},
					],
					usage: { input_tokens: 100, output_tokens: 10 },
				};
			});
			const turn = async (text: string, files?: Array<{ uri: string; name: string }>) => {
				const before = mock.requests().length;
				await client.session.prompt({ sessionID: session.id, text, ...(files ? { files } : {}) });
				await client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(60_000) });
				const listed = (await client.message.list({ sessionID: session.id })) as { data: Row[] };
				const failure = host
					.stderr()
					.split("\n")
					.find((line) => line.includes("Failed to drain Session") || line.includes("source.data"))
					?.slice(0, 400);
				expect({
					text,
					outcome: listed.data.find((row) => row.type === "idle")?.outcome,
					failure,
				}).toEqual({ text, outcome: "succeeded", failure: undefined });
				const bodies = mock
					.requests()
					.slice(before)
					.map((request) => request.body as Body)
					.filter((body) => body.model === "mock-model" && JSON.stringify(body).includes(text));
				expect(bodies.length).toBeGreaterThan(0);
				return bodies;
			};
			const element = scenario === "tool-result" ? toolImage : attachmentElements;

			let firstImage: Body | undefined;
			if (scenario === "tool-result") {
				await turn("IMAGE-TURN read pixel.png");
				expect(issued).toBe(true);
			} else if (scenario === "empty-text-file") {
				await turn("IMAGE-TURN what is in these notes?", [
					{ uri: "data:text/plain;base64,", name: "notes.txt" },
				]);
			} else if (scenario === "empty-directory") {
				const directory = join(host.cwd, "empty-dir");
				mkdirSync(directory);
				await turn("IMAGE-TURN what is in this folder?", [
					{ uri: `file://${directory}`, name: "empty-dir" },
				]);
			} else {
				firstImage = (await turn("IMAGE-TURN what is in this image?", [
					{ uri: `data:image/png;base64,${PNG_BASE64}`, name: "pixel.png" },
				])).at(-1);
			}

			const emptyInlineType = scenario === "empty-text-file" || scenario === "empty-directory";
			const storedAsBlob = hasMediaBlob && !(hasDiskBlobs && emptyInlineType);
			// OpenCode 2.6 keeps text and directories inline even with media_blob enabled.
			const databasePath = gaDatabasePath(host.env.XDG_DATA_HOME!, "latest", host.env);
			const blobs = join(host.env.XDG_DATA_HOME!, "opencode", "blobs");
			const reader = new V2StoreReader(databasePath);
			let reference: string | undefined;
			let rowID: string | undefined;
			try {
				const history = reader.history(session.id);
				if (scenario === "tool-result") {
					const stored = history
						.filter((row) => row.type === "assistant")
						.flatMap((row) => (row.data.content ?? []) as Array<{ state?: { content?: StoredFile[] } }>)
						.flatMap((part) => part.state?.content ?? [])
						.find((entry) => (entry as { type?: string }).type === "file");
					evidence.storedToolContent = stored;
					reference = stored?.uri;
				} else {
					const row = history.find(
						(entry) => entry.type === "user" && JSON.stringify(entry.data).includes("IMAGE-TURN"),
					);
					rowID = row?.id;
					const [stored] = (row?.data.files ?? []) as StoredFile[];
					evidence.storedFile = {
						...stored,
						data: stored?.data === undefined ? undefined : `<${stored.data.length} chars>`,
					};
					reference = stored?.uri;
					if (!storedAsBlob) expect(stored?.data).toBe(emptyInlineType ? "" : PNG_BASE64);
				}
			} finally {
				reader.close();
			}
			if (storedAsBlob) expect(reference).toMatch(/^media:[0-9a-f]{64}$/);
			else expect(reference === undefined || reference.startsWith("data:")).toBe(true);
			const originalLabel = hasDiskBlobs && firstImage ? {
				type: "input_text",
				text: `The attached file "pixel.png" is also saved, read-only, at "${join(blobs, reference!.slice(6))}" (image/png). To edit or move it, copy it to a path ending in .png and make the copy writable.`,
			} : undefined;
			if (originalLabel) {
				expect(attachmentElements(firstImage!)).toBe(JSON.stringify([
					originalLabel,
					{ type: "input_image", image_url: `data:image/png;base64,${PNG_BASE64}`, detail: "auto" },
				]));
			}
			const deleteBlob = () => {
				if (hasDiskBlobs) {
					unlinkSync(join(blobs, reference!.slice(6)));
					return;
				}
				const db = openTestDb(databasePath);
				try {
					db.prepare("DELETE FROM blob_ref WHERE hash = ?").run(reference!.slice(6));
					db.prepare("DELETE FROM blob WHERE hash = ?").run(reference!.slice(6));
				} finally {
					db.close();
				}
			};
			/** Stop the host, optionally edit its store while it is down, and start it again. */
			const restart = async (whileStopped?: () => void) => {
				await host.stopHost();
				whileStopped?.();
				host = await spawnOpencode2({
					...options,
					existingIsolation: { root: host.root, env: host.env, cwd: host.cwd },
					existingMock: { mock, baseURL: host.mockBaseURL },
				});
				client = connect();
				await waitForPluginActive(client, host.cwd);
			};

			// The blob is gone, as after the host's own cleanup: the host renders its stand-in.
			if (scenario === "missing-blob") {
				// A running 2.6 host can still have the deleted payload in its memory cache.
				if (hasDiskBlobs) await restart(deleteBlob);
				else deleteBlob();
			}
			if (scenario === "empty-image") {
				// An image with no bytes: a zero-byte blob, or `data: ""` where rows are inline.
				// The host is stopped while its store is edited, then reads the row afresh.
				await restart(() => {
					const db = openTestDb(databasePath);
					try {
						if (hasDiskBlobs) {
							// A real empty payload has its own hash; overwriting the PNG's bytes
							// would simulate a corrupt blob, not a valid zero-byte attachment.
							const hash = createHash("sha256").digest("hex");
							writeFileSync(join(blobs, hash), "", { mode: 0o444 });
							db.prepare("UPDATE blob_v2 SET hash = ?, bytes = 0 WHERE session_id = ? AND hash = ?")
								.run(hash, session.id, reference!.slice(6));
							db.prepare("UPDATE session_message SET data = json_set(data, '$.files[0].uri', ?) WHERE id = ?")
								.run(`media:${hash}`, rowID!);
						} else if (hasMediaBlob)
							db.prepare("UPDATE blob SET data = ?, bytes = 0 WHERE hash = ?").run(
								new Uint8Array(0),
								reference!.slice(6),
							);
						else
							db.prepare(
								"UPDATE session_message SET data = json_set(data, '$.files[0].data', '') WHERE id = ?",
							).run(rowID!);
					} finally {
						db.close();
					}
				});
			}

			mock.setDefault({ text: "pressure answer", usage: { input_tokens: 15_000, output_tokens: 10 } });
			// The rendering from live history, before any checkpoint exists.
			const hostRendered = element((await turn("PRESSURE-TURN")).at(-1)!);
			evidence.hostRendered = hostRendered;
			// The previously served text slot keeps its original bytes for the prompt cache, even
			// when a blob is edited outside OpenCode. The media itself follows the store:
			// an absent image disappears; an empty payload produces the validation notice.
			const missing = originalLabel ? JSON.stringify([originalLabel]) : MISSING_PIXEL;
			if (scenario === "missing-blob") {
				expect(hostRendered).toBe(missing);
			} else if (scenario === "empty-image" && Bun.semver.satisfies(version, ">=2.4.6")) {
				// OpenCode 2.4.6 validates empty image payloads before sending a provider request.
				expect(hostRendered).toBe(
					JSON.stringify([
						...(originalLabel ? [originalLabel] : []),
						{
							type: "input_text",
							text: 'ERROR: Cannot read "pixel.png" (the image data is empty or not valid base64). Inform the user.',
						},
					]),
				);
			} else {
				expect(hostRendered).toContain(
					{
						"empty-image": '"image_url":"data:image/png;base64,"',
						"empty-text-file": "Attached file: notes.txt",
						"empty-directory": "Attached directory: ",
					}[scenario as string] ?? PNG_BASE64,
				);
			}
			mock.setDefault({ text: "ok", usage: { input_tokens: 100, output_tokens: 20 } });
			const after = [await turn("AFTER-FOLD-1")];
			// The first restore above read the blob. Deleted now, it is still served in this
			// process (the replay record is retained), but not once the record is rebuilt
			// after a restart.
			if (scenario === "deleted-after-read") deleteBlob();
			after.push(await turn("AFTER-FOLD-2"));

			// A fresh process has seen no host media asset in any draft yet.
			await restart();
			after.push(await turn("AFTER-RESTART-1"));
			const expected = [
				hostRendered,
				hostRendered,
				scenario === "deleted-after-read" ? missing : hostRendered,
			];

			// Precondition: the host checkpointed after the image row, so the image reaches
			// the request only through Magic Context's restore.
			const check = new V2StoreReader(databasePath);
			try {
				const cut = check.latestCompaction(session.id);
				expect(cut?.data.status).toBe("completed");
				const imageRow = check
					.history(session.id)
					.find((row) => JSON.stringify(row.data).includes("IMAGE-TURN"));
				expect(check.sequenceForId(session.id, imageRow!.id)!).toBeLessThan(cut!.seq);
			} finally {
				check.close();
			}
			evidence.restored = after.map((bodies) => bodies.map(element));
			for (const [index, bodies] of after.entries())
				for (const body of bodies) expect(element(body)).toBe(expected[index]!);
			expect(log()).not.toContain("attachment replaced by a note");
			// Every database the host holds open is inside this test's throwaway root.
			const databases = inspectOpenFiles(host.pid!, host.root, host.env).filter((path) =>
				/\.(?:db|sqlite)(?:-(?:wal|shm))?$/.test(path),
			);
			evidence.openDatabases = [...new Set(databases)];
			expect(databases.length).toBeGreaterThan(0);
			expect(databases.every((path) => path.startsWith(host.root))).toBe(true);
		} catch (error) {
			console.error(host.stderr().slice(-3000), log().slice(-6000));
			throw error;
		} finally {
			console.log(`ISSUE1011_EVIDENCE ${JSON.stringify(evidence)}`);
			await host.stop();
		}
	}, 240_000);
}

// Sessions a released plugin already left stuck must recover with the fixed plugin and no
// user action. Runs only when MC_E2E_RELEASED_PLUGIN names an installed released plugin
// package (for example `@cortexkit/opencode-magic-context@0.49.91` installed with npm): the
// released plugin folds the session and fails every later prompt, then the plugin under
// test takes over the same stores and the next prompt goes through with the image back.
const releasedPlugin = process.env.MC_E2E_RELEASED_PLUGIN;
test.skipIf(!releasedPlugin || !hasMediaBlob)(
	`a session the released plugin left stuck recovers with this plugin (OpenCode ${version})`,
	async () => {
		const fixture = isolation();
		const logPath = join(fixture.root, "magic-context.log");
		fixture.env.MAGIC_CONTEXT_LOG_PATH = logPath;
		const options = {
			modelContextLimit: 16_000,
			modelOutputLimit: 1024,
			visionModel: true,
			extraConfig: { experimental: { media_blob: true } },
			magicContextConfig: {
				historian: { disable: true },
				dreamer: { disable: true },
				memory: { enabled: false },
			},
			mockResponse: { text: "ok", usage: { input_tokens: 100, output_tokens: 20 } },
		};
		let host = await spawnOpencode2({
			...options,
			magicContextPlugin: releasedPlugin,
			// Let the released plugin create its own schema before the current plugin upgrades it.
			prepareContextDatabase: false,
			existingIsolation: fixture,
		});
		const mock = host.mock;
		const log = () => (existsSync(logPath) ? readFileSync(logPath, "utf8") : "");
		const connect = () =>
			OpenCode.make({
				baseUrl: host.url,
				headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
			});
		const evidence: Record<string, unknown> = { version, releasedPlugin, root: fixture.root };
		try {
			let client = connect();
			const session = await client.session.create({
				location: { directory: host.cwd },
				model: { providerID: "openai", id: "mock-model" },
			});
			await waitForPluginActive(client, host.cwd);
			const turn = async (text: string, files?: Array<{ uri: string; name: string }>) => {
				const before = mock.requests().length;
				const stderrBefore = host.stderr().length;
				await client.session.prompt({ sessionID: session.id, text, ...(files ? { files } : {}) });
				await client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(60_000) });
				const listed = (await client.message.list({ sessionID: session.id })) as { data: Row[] };
				return {
					outcome: listed.data.find((row) => row.type === "idle")?.outcome,
					failure: host
						.stderr()
						.slice(stderrBefore)
						.split("\n")
						.find((line) => line.includes("Failed to drain Session"))
						?.match(/TypeError: [^\\]*/)?.[0],
					bodies: mock
						.requests()
						.slice(before)
						.map((request) => request.body as Body)
						.filter((body) => body.model === "mock-model" && JSON.stringify(body).includes(text)),
				};
			};
			expect((await turn("IMAGE-TURN what is in this image?", [
				{ uri: `data:image/png;base64,${PNG_BASE64}`, name: "pixel.png" },
			])).outcome).toBe("succeeded");
			mock.setDefault({ text: "pressure answer", usage: { input_tokens: 15_000, output_tokens: 10 } });
			const pressure = await turn("PRESSURE-TURN");
			expect(pressure.outcome).toBe("succeeded");
			const hostRendered = attachmentElements(pressure.bodies.at(-1)!);
			expect(hostRendered).toContain(PNG_BASE64);
			mock.setDefault({ text: "ok", usage: { input_tokens: 100, output_tokens: 20 } });
			// The released plugin: every prompt after the fold fails before any provider call.
			const stuck = [await turn("STUCK-1"), await turn("STUCK-2")];
			evidence.stuck = stuck.map(({ outcome, failure, bodies }) => ({
				outcome,
				failure,
				providerRequests: bodies.length,
			}));
			for (const attempt of stuck) {
				expect(attempt.outcome).toBe("failed");
				expect(attempt.failure).toMatch(/undefined is not an object \(evaluating '\w+\.source\.data\.length'\)/);
				expect(attempt.bodies).toHaveLength(0);
			}

			// The plugin under test takes over the same stores.
			await host.stopHost();
			host = await spawnOpencode2({
				...options,
				existingIsolation: { root: host.root, env: host.env, cwd: host.cwd },
				existingMock: { mock, baseURL: host.mockBaseURL },
			});
			client = connect();
			await waitForPluginActive(client, host.cwd);
			const recovered = await turn("RECOVERED-1");
			evidence.recovered = {
				outcome: recovered.outcome,
				failure: recovered.failure,
				image: recovered.bodies.map(attachmentElements),
			};
			expect(recovered.outcome).toBe("succeeded");
			expect(recovered.failure).toBeUndefined();
			expect(recovered.bodies.length).toBeGreaterThan(0);
			for (const body of recovered.bodies) expect(attachmentElements(body)).toBe(hostRendered);
			const databases = inspectOpenFiles(host.pid!, host.root, host.env).filter((path) =>
				/\.(?:db|sqlite)(?:-(?:wal|shm))?$/.test(path),
			);
			evidence.openDatabases = [...new Set(databases)];
			expect(databases.length).toBeGreaterThan(0);
			expect(databases.every((path) => path.startsWith(host.root))).toBe(true);
		} catch (error) {
			console.error(host.stderr().slice(-3000), log().slice(-6000));
			throw error;
		} finally {
			console.log(`ISSUE1011_RECOVERY_EVIDENCE ${JSON.stringify(evidence)}`);
			await host.stop();
		}
	},
	240_000,
);
