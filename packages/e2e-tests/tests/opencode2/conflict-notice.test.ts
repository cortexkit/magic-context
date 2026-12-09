import { expect, test } from "bun:test";
import { OpenCode } from "@opencode/client";
import { spawnOpencode2, waitForPluginLog } from "../../src/opencode2-runner/spawn";
import { captureTui, ptyCaptureAvailable } from "../../src/opencode2-runner/tui-capture";

/**
 * Magic Context on a real OpenCode 2 host whose project also configures DCP, a
 * second context manager. The current conflict scanner reads the `plugin` key,
 * so the DCP entry goes there. Whether the host manages to install and load DCP
 * itself (it needs the network) does not matter: Magic Context's decision rests
 * on the configuration.
 *
 * Magic Context must stay out of the conversation: the turn is served by the
 * host, and no byte of the notice reaches a request. The terminal UI is where
 * the person learns why: an alert and a sidebar that name the conflict and the
 * doctor command.
 */
const DCP_REASON =
	"opencode-dcp plugin is installed — it conflicts with Magic Context's context management";
const DOCTOR = "npx @cortexkit/magic-context@latest doctor";

/** Fragments that only the conflict notice or its log lines contain. */
const NOTICE_FRAGMENTS = [
	"Magic Context Disabled",
	"Magic Context turned itself off",
	"Magic Context · off",
	"conflicts with Magic Context",
	"@cortexkit/magic-context",
	"conflicting context hooks",
];

test("a conflicted OpenCode 2 project serves turns untouched and the terminal names the conflict", async () => {
	expect(ptyCaptureAvailable()).toBe(true);
	const host = await spawnOpencode2({
		extraConfig: { plugin: ["@tarquinen/opencode-dcp"] },
	});
	try {
		const client = OpenCode.make({
			baseUrl: host.url,
			headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
		});
		const session = await client.session.create({
			title: "conflict notice",
			location: { directory: host.cwd },
			model: { providerID: "openai", id: "mock-model" },
		});
		const before = host.mock.requests().length;
		await client.session.prompt({ sessionID: session.id, text: "a turn under a conflict" });
		await client.session.wait(
			{ sessionID: session.id },
			{ signal: AbortSignal.timeout(60_000) },
		);

		// The host served the turn; Magic Context neither refused nor shaped it.
		const requests = host.mock.requests().slice(before);
		expect(requests.length).toBeGreaterThan(0);
		const bodies = requests.map((request) => JSON.stringify(request.body));
		expect(bodies.some((body) => body.includes("a turn under a conflict"))).toBe(true);
		for (const fragment of NOTICE_FRAGMENTS) {
			expect({ fragment, found: bodies.some((body) => body.includes(fragment)) }).toEqual({
				fragment,
				found: false,
			});
		}

		// The server still says why on its console and in the plugin log.
		const line = `[magic-context] v2 setup disabled by conflicting context hooks: ${DCP_REASON}`;
		expect(host.stderr()).toContain(line);
		expect(await waitForPluginLog(host.env, line)).toContain(line);

		// The terminal boots its own server against the same throwaway roots, so
		// the serve host has to let go of the store first.
		await host.stopHost();
		const capture = await captureTui({
			env: host.env,
			root: host.root,
			cwd: host.cwd,
			sessionID: session.id,
			markers: ["Magic Context Disabled", "Magic Context · off", "opencode-dcp plugin", DOCTOR],
			timeoutMs: 120_000,
		});
		expect({ missing: capture.missing }).toEqual({ missing: [] });
		// The running panel's header must not paint while Magic Context is off.
		expect(capture.text).not.toContain("▼ Magic Context");
		expect(
			capture.openDatabases.filter((path) => !path.startsWith(`${host.root}/`)),
		).toEqual([]);
		const pluginLog = await waitForPluginLog(
			host.env,
			"v2 TUI: Magic Context is off for this project",
		);
		expect(pluginLog).toContain(
			`[magic-context] v2 TUI: Magic Context is off for this project: ${DCP_REASON}`,
		);
	} finally {
		await host.stop();
	}
}, 300_000);
