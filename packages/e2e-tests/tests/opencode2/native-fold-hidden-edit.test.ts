import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { gzipSync } from "node:zlib";
import { OpenCode } from "@opencode/client";
import { Database } from "../../../plugin/src/shared/sqlite";
import { CHECKPOINT_NOTE } from "../../../plugin/src/v2/fold/summary";
import { CLI, isolation, inspectOpenFiles, spawnOpencode2, waitForOpenCode2Observation, waitForPluginActive } from "../../src/opencode2-runner/spawn";

test("a hidden row edited in place expires cold fold provenance and rebuilds once through the shared gate", async () => {
    const fixture = isolation();
    fixture.env.MC_OC2_HOST_FOLD_ROWS = "999999";
    const options = { existingIsolation: fixture, compactionAuto: false, modelContextLimit: 100000, modelOutputLimit: 1024,
        magicContextConfig: { cache_ttl: "never", protected_tokens: 4000, historian: { disable: true }, dreamer: { disable: true }, memory: { enabled: false } } };
    let host = await spawnOpencode2(options);
    const clientFor = () => OpenCode.make({ baseUrl: host.url, headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` } });
    let client = clientFor();
    const samples: unknown[] = [];
    const sample = () => {
        const paths = inspectOpenFiles(host.pid!, fixture.root, host.env).filter(path => /\.db(?:-wal|-shm)?$/.test(path));
        expect(paths.length).toBeGreaterThan(0);
        expect(paths.every(path => path.startsWith(fixture.root + "/"))).toBe(true);
        samples.push({ pid: host.pid, paths });
    };
    try {
        await waitForPluginActive(client, fixture.cwd);
        const session = await client.session.create({ title: "hidden-row edit", location: { directory: fixture.cwd }, model: { providerID: "openai", id: "mock-model" } });
        const turn = async (text: string) => {
            const count = host.mock.requests().length;
            await client.session.prompt({ sessionID: session.id, text });
            await client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(60000) });
            const request = host.mock.requests().slice(count).at(-1)!;
            expect(request).toBeDefined();
            return request;
        };
        for (let i = 0; i < 9; i++) await turn(`BEFORE_EDIT_${i}: ${"history ".repeat(150)}`);
        await client.session.compact({ sessionID: session.id });
        await client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(60000) });
        const previous = await turn("warm compacted history");
        expect(JSON.stringify(previous.body.input)).toContain("BEFORE_EDIT_0");
        sample();
        await host.stopHost();
        host = await spawnOpencode2(options);
        client = clientFor();
        await waitForPluginActive(client, fixture.cwd);
        sample();
        const source = new Database(join(fixture.env.XDG_DATA_HOME!, "opencode", fixture.env.OPENCODE_DB!));
        source.exec("PRAGMA busy_timeout = 5000");
        let changed: { id: string; data: string };
        try {
            changed = source.prepare("SELECT id, data FROM session_message WHERE session_id=? AND type='user' ORDER BY seq LIMIT 1").get(session.id) as typeof changed;
            const data = JSON.parse(changed.data); data.text = "AFTER_HIDDEN_EDIT";
            source.prepare("UPDATE session_message SET data=?, time_updated=time_updated+1 WHERE id=?").run(JSON.stringify(data), changed.id);
        } finally { source.close(); }
        const offset = host.pluginLog().length;
        const edited = await turn("first continuation after in-place edit");
        expect(JSON.stringify(edited.body.input)).toContain("AFTER_HIDDEN_EDIT");
        expect(JSON.stringify(edited.body.input)).not.toContain("BEFORE_EDIT_0");
        const foldDecision = /m\[0\] HARD fold decision:.*executed=true bustsServedPrefix=true/;
        expect(host.pluginLog().slice(offset)).toMatch(foldDecision);
        const defer = await turn("defer after edited history rebuild");
        expect(JSON.stringify((defer.body.input as unknown[]).slice(0, (edited.body.input as unknown[]).length))).toBe(JSON.stringify(edited.body.input));
        await host.stopHost();
        host = await spawnOpencode2(options);
        client = clientFor();
        await waitForPluginActive(client, fixture.cwd);
        sample();
        const restarted = await turn("restart after edited history rebuild");
        expect(JSON.stringify((restarted.body.input as unknown[]).slice(0, (defer.body.input as unknown[]).length))).toBe(JSON.stringify(defer.body.input));
        console.log("HIDDEN_EDIT_EVIDENCE_GZIP " + gzipSync(JSON.stringify({ version: process.env.MC_E2E_OPENCODE2_VERSION, root: fixture.root, changed, previous: previous.rawBody, edited: edited.rawBody, defer: defer.rawBody, restarted: restarted.rawBody, samples, log: host.pluginLog().slice(offset) })).toString("base64"));
    } finally { await host.stop(); }
}, 180000);

const changedCatalog = "The Code Mode tool catalog has changed.";
const replacementCatalog = `${changedCatalog} This catalog supersedes the previous Code Mode tool catalog.`;
const packedChangedCatalog = "Code Mode catalog updated.";
const packedNamespaceUpdate = "Added or updated namespaces (replaces any earlier entry):";
const packedNamespaceRemoval = "Namespaces no longer available (do not call):";
const hostUsesCatalogDeltas = (version: string) => Number(/^opencode v2\.(\d+)\./.exec(version)?.[1]) >= 3;

test("a rebuild retires superseding instruction catalogs without dropping deltas or changing defer replay", async () => {
    const fixture = isolation();
    fixture.env.MC_OC2_HOST_FOLD_ROWS = "999999";
    const control = join(fixture.root, "catalog-description.txt");
    const observed = join(fixture.root, "instruction-wire.json");
    writeFileSync(control, "CATALOG_INITIAL");
    const plugin = join(fixture.root, "catalog-producer");
    mkdirSync(plugin);
    writeFileSync(join(plugin, "server.js"), `
        import { readFileSync, writeFileSync } from "node:fs";
        export default { id: "catalog-producer", async setup(context) {
            await context.tool.transform(editor => {
                editor.namespace({ name: "catalog879", description: readFileSync(${JSON.stringify(control)}, "utf8") });
                editor.add({ name: "catalog879_probe", description: "Inspect the fixture catalog",
                    input: { type: "object", properties: {} }, options: { namespace: "catalog879", codemode: true },
                    async execute() { return { content: "fixture" }; }
                });
            });
            await context.session.hook("prompt", async () => { await context.tool.reload(); });
            await context.session.hook("context", draft => {
                writeFileSync(${JSON.stringify(observed)}, JSON.stringify(draft.messages.filter(message => message.role === "system")));
            });
        }};
    `);
    const host = await spawnOpencode2({ existingIsolation: fixture, prePlugin: plugin,
        compactionAuto: false, modelContextLimit: 302000, modelOutputLimit: 1024,
        additionalModelIDs: ["catalog-rebuild"],
        magicContextConfig: { cache_ttl: "never", protected_tokens: 4000,
            historian: { disable: true }, dreamer: { disable: true }, memory: { enabled: false } },
    });
    const client = OpenCode.make({ baseUrl: host.url,
        headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` } });
    const source = new Database(join(fixture.env.XDG_DATA_HOME!, "opencode", fixture.env.OPENCODE_DB!));
    source.exec("PRAGMA busy_timeout = 5000");
    const db = new Database(join(fixture.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"));
    try {
        db.exec("PRAGMA busy_timeout = 5000");
        await waitForPluginActive(client, fixture.cwd);
        const session = await client.session.create({ location: { directory: fixture.cwd },
            model: { providerID: "openai", id: "mock-model" } });
        const turn = async (text: string) => {
            const start = host.mock.requests().length;
            await client.session.prompt({ sessionID: session.id, text });
            await client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(60000) });
            const requests = host.mock.requests().slice(start);
            const request = requests.at(-1);
            expect(request).toBeDefined();
            return request!;
        };
        await turn("Establish the cache.");
        writeFileSync(control, "CATALOG_FIRST_REPLACEMENT");
        await turn("Observe the first catalog.");
        writeFileSync(control, "CATALOG_SECOND_REPLACEMENT");
        const held = await turn("Observe another catalog without rebuilding.");
        const wire = (value: unknown) => JSON.stringify(value, (key, item) => key === "cache_control" ? undefined : item);
        expect(wire(held.body.input)).toContain("CATALOG_FIRST_REPLACEMENT");
        expect(wire(held.body.input)).toContain("CATALOG_SECOND_REPLACEMENT");
        const rows = source.prepare("SELECT id, data FROM session_message WHERE session_id=? AND type='system' ORDER BY seq").all(session.id) as Array<{ id: string; data: string }>;
        const catalogs = rows.filter(row => JSON.parse(row.data).metadata?.instructionSources?.includes("core/codemode"));
        expect(catalogs).toHaveLength(2);
        // OpenCode 2.3+ sends a shorter catalog delta when it can, even if the
        // catalog is partial. A delta does not supersede the full earlier catalog.
        const deltas = hostUsesCatalogDeltas(spawnSync(CLI, ["--version"], { encoding: "utf8", env: fixture.env }).stdout);
        const deltaPrefix = Bun.semver.satisfies(host.version, ">=2.6.0")
            ? `${packedChangedCatalog}\n\n${packedNamespaceUpdate}`
            : `${changedCatalog}\n\nNew tools are available:`;
        for (const row of catalogs) {
            expect(JSON.parse(row.data).text).toStartWith(deltas ? deltaPrefix : replacementCatalog);
        }
        const incoming = JSON.parse(readFileSync(observed, "utf8")) as Array<{ id?: string; content: unknown }>;
        const incomingCatalogs = incoming.filter(message => wire(message.content).includes("CATALOG_"));
        expect(incomingCatalogs).toHaveLength(2);
        expect(incomingCatalogs.map(message => message.id)).toEqual(
            Bun.semver.satisfies(host.version, ">=2.7.0")
                ? catalogs.map(row => row.id)
                : catalogs.map(() => undefined),
        );
        const unchanged = await turn("Keep the same prefix.");
        expect(wire((unchanged.body.input as unknown[]).slice(0, (held.body.input as unknown[]).length))).toBe(wire(held.body.input));
        await client.session.switchModel({ sessionID: session.id, model: { providerID: "openai", id: "catalog-rebuild" } });
        const rebuilt = await turn("A model switch already rebuilds the prefix.");
        if (deltas) expect(wire(rebuilt.body.input)).toContain("CATALOG_FIRST_REPLACEMENT");
        else expect(wire(rebuilt.body.input)).not.toContain("CATALOG_FIRST_REPLACEMENT");
        expect(wire(rebuilt.body.input)).toContain("CATALOG_SECOND_REPLACEMENT");
        const lane = db.prepare("SELECT json_extract(trailing_blank_decisions, '$.instructionSupersession') AS ids FROM session_meta WHERE session_id=?").get(session.id) as { ids: string | null };
        const retired = JSON.parse(lane.ids ?? "[]");
        expect(retired).toEqual(deltas ? [] : [catalogs[0]!.id]);
        const replay = await turn("Replay the catalog choice.");
        expect(wire((replay.body.input as unknown[]).slice(0, (rebuilt.body.input as unknown[]).length))).toBe(wire(rebuilt.body.input));
        const paths = inspectOpenFiles(host.pid!, fixture.root, host.env).filter(path => /\.db(?:-wal|-shm)?$/.test(path));
        expect(paths.length).toBeGreaterThan(0);
        expect(paths.every(path => path.startsWith(fixture.root + "/"))).toBe(true);
        console.log("INSTRUCTION_SUPERSESSION_HOST_EVIDENCE", JSON.stringify({
            version: process.env.MC_E2E_OPENCODE2_VERSION, root: fixture.root,
            storedIDs: catalogs.map(row => row.id), incomingIDsAbsent: incomingCatalogs.every(message => message.id === undefined),
            retiredIDs: retired, heldBoth: true, deferredPrefixIdentical: true,
            rebuildingKeptNewestOnly: !deltas, replayPrefixIdentical: true, paths,
        }));
    } finally { source.close(); db.close(); await host.stop(); }
}, 180000);

// A minimal MCP server over stdio (newline-delimited JSON-RPC): it answers the
// initialize handshake with server instructions and lists fixed tools. The
// "stable" server lists enough tools with long descriptions to make OpenCode's
// Code Mode catalog partial. Older hosts restate the full partial catalog on
// every change; 2.3+ prefer a shorter delta if one is available.
const TOY_MCP_SERVER = `
const name = process.argv[2];
const tools = name === "stable"
    ? Array.from({ length: 60 }, (_, i) => ({
        name: "lookup_" + String(i).padStart(2, "0"),
        description: "Look up stable fixture record " + i + " " + "with a deliberately long description ".repeat(4),
        inputSchema: { type: "object", properties: { id: { type: "string" } } },
    }))
    : [{ name: "probe", description: "Probe the toggling fixture server", inputSchema: { type: "object", properties: {} } }];
const instructions = name.toUpperCase() + "_SERVER_GUIDANCE: use the " + name + " fixture tools.";
const send = (message) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\\n");
const results = {
    initialize: (params) => ({
        protocolVersion: params?.protocolVersion ?? "2025-06-18",
        capabilities: { tools: {}, prompts: {}, resources: {} },
        serverInfo: { name, version: "1.0.0" },
        instructions,
    }),
    "tools/list": () => ({ tools }),
    "tools/call": () => ({ content: [{ type: "text", text: "fixture" }] }),
    "prompts/list": () => ({ prompts: [] }),
    "resources/list": () => ({ resources: [] }),
    "resources/templates/list": () => ({ resourceTemplates: [] }),
    ping: () => ({}),
};
let buffer = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
    buffer += chunk;
    for (let end = buffer.indexOf("\\n"); end >= 0; end = buffer.indexOf("\\n")) {
        const line = buffer.slice(0, end).trim();
        buffer = buffer.slice(end + 1);
        if (!line) continue;
        const message = JSON.parse(line);
        if (message.id === undefined) continue;
        const result = results[message.method];
        send(result
            ? { id: message.id, result: result(message.params) }
            : { id: message.id, error: { code: -32601, message: "Method not found" } });
    }
});
`;

for (const endConnected of [true, false]) {
test(`MCP catalog replay keeps the newest restatement or the ordered deltas across rebuilds, and the checkpoint baseline alone states the current catalog (toggle server ${endConnected ? "connected" : "disconnected"})`, async () => {
    const fixture = isolation();
    fixture.env.MC_OC2_HOST_FOLD_ROWS = "999999";
    const script = join(fixture.root, "toy-mcp.mjs");
    writeFileSync(script, TOY_MCP_SERVER);
    const observer = join(fixture.root, "catalog-observer");
    const registry = join(fixture.root, "registered-tools.json");
    mkdirSync(observer);
    writeFileSync(join(observer, "server.js"), `
        import { renameSync, writeFileSync } from "node:fs";
        const path = ${JSON.stringify(registry)};
        export default { id: "catalog-observer", async setup(context) {
            await context.tool.transform(editor => {
                const tools = editor.list().map(tool => tool.description);
                writeFileSync(path + ".next", JSON.stringify(tools));
                renameSync(path + ".next", path);
            });
        }};
    `);
    const server = (name: string) => ({ type: "local", command: [process.execPath, script, name] });
    const host = await spawnOpencode2({ existingIsolation: fixture,
        probePlugin: observer,
        compactionAuto: false, modelContextLimit: 302000, modelOutputLimit: 1024,
        additionalModelIDs: ["catalog-rebuild"],
        extraConfig: { mcp: { servers: { stable: server("stable"), toggle: server("toggle") } } },
        magicContextConfig: { cache_ttl: "never", protected_tokens: 4000,
            historian: { two_pass: false }, dreamer: { disable: true }, memory: { enabled: false } },
    });
    // The historian publishes one compartment when /ctx-wrapup asks for it.
    const historianRequest = (body: unknown) => /Messages (\d+)-(\d+):/.test(JSON.stringify(body));
    host.mock.addMatcher((body: unknown) => {
        const range = JSON.stringify(body).match(/Messages (\d+)-(\d+):/);
        if (!range) return null;
        return { text: `<compartment start="${range[1]}" end="${range[2]}" title="Retained history"><p1>HIST_SUMMARY preserves the earlier work.</p1></compartment>`, usage: { input_tokens: 100, output_tokens: 40 } };
    });
    const client = OpenCode.make({ baseUrl: host.url,
        headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` } });
    const location = { directory: fixture.cwd };
    const source = new Database(join(fixture.env.XDG_DATA_HOME!, "opencode", fixture.env.OPENCODE_DB!));
    try {
        source.exec("PRAGMA busy_timeout = 5000");
        await waitForPluginActive(client, fixture.cwd);
        await waitForPluginActive(client, fixture.cwd, "catalog-observer");
        const status = async (name: string, want: string) => {
            const deadline = Date.now() + 30_000;
            for (;;) {
                const { data } = await client.mcp.list({ location });
                const found = data.find(entry => entry.name === name) as { status?: { status?: string } } | undefined;
                if (found?.status?.status === want) return;
                if (Date.now() > deadline) throw new Error(`MCP server ${name} never reached ${want}: ${JSON.stringify(data)}\n${host.stderr().slice(-8000)}`);
                await Bun.sleep(100);
            }
        };
        await status("stable", "connected");
        await status("toggle", "connected");
        const session = await client.session.create({ location, model: { providerID: "openai", id: "mock-model" } });
        const turn = async (text: string) => {
            const start = host.mock.requests().length;
            await client.session.prompt({ sessionID: session.id, text });
            await client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(60000) });
            const request = host.mock.requests().slice(start).filter(candidate => !historianRequest(candidate.body)).at(-1);
            expect(request).toBeDefined();
            return request!;
        };
        const waitForCatalog = (connected: boolean) => waitForOpenCode2Observation(host,
            `the OpenCode tool registry to ${connected ? "add" : "remove"} the toggle server's probe`, () => {
                const tools = existsSync(registry) ? JSON.parse(readFileSync(registry, "utf8")) as string[] : [];
                const stable = tools.some(description => description.includes("Look up stable fixture record"));
                const toggle = tools.some(description => description.includes("Probe the toggling fixture server"));
                return stable && toggle === connected ? true : undefined;
            });
        const toggle = async (connect: boolean) => {
            if (connect) await client.mcp.connect({ server: "toggle", location });
            else await client.mcp.disconnect({ server: "toggle", location });
            await status("toggle", connect ? "connected" : "disabled");
            // The MCP connection status changes before the host reloads its tools.
            await waitForCatalog(connect);
        };
        const wire = (value: unknown) => JSON.stringify(value, (key, item) => key === "cache_control" ? undefined : item);
        const hostVersion = spawnSync(CLI, ["--version"], { encoding: "utf8", env: fixture.env }).stdout.trim();
        const deltas = hostUsesCatalogDeltas(hostVersion);
        const packedCatalog = Bun.semver.satisfies(host.version, ">=2.6.0");
        const deltaHeader = packedCatalog ? packedChangedCatalog : changedCatalog;
        const removalHeading = packedCatalog ? packedNamespaceRemoval : "The following tool namespaces are no longer available";
        const additionHeading = packedCatalog ? packedNamespaceUpdate : "New tools are available:";
        const catalogShowsNamespaceCounts = Bun.semver.satisfies(host.version, ">=2.4.5");
        const served: Record<string, number> = {};
        const updates: Record<string, string[]> = {};
        const record = (key: string, request: { body: { input?: unknown } }) => {
            const input = request.body.input as Array<{ role?: string; content?: string }>;
            if (deltas) updates[key] = input
                .filter(({ role, content }) => role === "developer" && typeof content === "string" && content.startsWith(deltaHeader))
                .map(({ content }) => content!);
            served[key] = deltas ? updates[key]!.length : wire(input).split(replacementCatalog).length - 1;
        };
        const catalogRows = () => (source.prepare("SELECT id, data FROM session_message WHERE session_id=? AND type='system' ORDER BY seq").all(session.id) as Array<{ id: string; data: string }>)
            .map(row => ({ id: row.id, ...(JSON.parse(row.data) as { text: string; metadata?: { instructionSources?: string[] } }) }))
            .filter(row => row.metadata?.instructionSources?.includes("core/codemode"));
        await waitForCatalog(true);
        await turn("Establish the cache.");
        let connected = true;
        for (let i = 0; i < 6; i++) {
            connected = !connected;
            await toggle(connected);
            record(`toggle ${i}`, await turn(`Toggle ${i}: toggle server ${connected ? "connected" : "disconnected"}.`));
        }
        const rows = catalogRows();
        await client.session.switchModel({ sessionID: session.id, model: { providerID: "openai", id: "catalog-rebuild" } });
        record("model switch rebuild", await turn("A model switch already rebuilds the prefix."));
        for (let i = 6; i < 8; i++) {
            connected = !connected;
            await toggle(connected);
            record(`toggle ${i}`, await turn(`Toggle ${i}: toggle server ${connected ? "connected" : "disconnected"}.`));
        }
        // Publish history before compacting. With history to move into the
        // frozen head, a manual /compact rebuilds that head on every version, so
        // the pass after it is a rebuild that the catalog retirement can ride.
        for (let i = 0; i < 4; i++) await turn(`HISTORY_${i}: ${"durable history ".repeat(50)}`);
        await client.session.command({ sessionID: session.id, name: "ctx-wrapup", text: "2" });
        const historyDeadline = Date.now() + 60_000;
        for (;;) {
            const context = new Database(join(fixture.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"));
            try {
                context.exec("PRAGMA busy_timeout = 5000");
                const { n } = context.prepare("SELECT COUNT(*) AS n FROM compartments WHERE session_id=?").get(session.id) as { n: number };
                const { state } = context.prepare("SELECT wrapup_in_progress_state AS state FROM session_meta WHERE session_id=?").get(session.id) as { state: string | null };
                if (n > 0 && !state) break;
            } finally { context.close(); }
            if (Date.now() > historyDeadline) throw new Error(`the historian published no history\n${host.stderr().slice(-8000)}\n${host.pluginLog().slice(-8000)}`);
            await Bun.sleep(100);
        }
        await client.session.command({ sessionID: session.id, name: "ctx-flush", text: "" });
        record("after flush", await turn("Continue after publishing history."));
        // Disconnected is OpenCode's "disabled" state for a server the user
        // turned off; the variant ending disconnected toggles once more.
        const toggles = endConnected ? 10 : 11;
        for (let i = 8; i < toggles; i++) {
            connected = !connected;
            await toggle(connected);
            record(`toggle ${i}`, await turn(`Toggle ${i}: toggle server ${connected ? "connected" : "disconnected"}.`));
        }
        expect(connected).toBe(endConnected);
        const allDeltas = deltas ? catalogRows().map(row => row.text) : [];
        await client.session.compact({ sessionID: session.id });
        await client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(60000) });
        const compactLogStart = host.pluginLog().length;
        const afterFold = await turn("Continue after the host fold.");
        record("after host fold", afterFold);
        const permissionLine = /rewrite permission: allowed=(\w+) ride=(\S+)/;
        const compactLog = host.pluginLog().slice(compactLogStart);
        const permission = permissionLine.exec(compactLog);
        const postCompact = { rebuilt: permission?.[1] === "true", ride: permission?.[2] ?? "not logged",
            foldReason: /HARD fold decision: reason=(\S+)/.exec(compactLog)?.[1] ?? "none",
            headChanged: /host checkpoint head: changed=(\w+)/.exec(compactLog)?.[1] ?? "not logged" };
        const compaction = source.prepare("SELECT data FROM session_message WHERE session_id=? AND type='compaction' ORDER BY seq DESC LIMIT 1").get(session.id) as { data: string };
        const storedSummary = (JSON.parse(compaction.data) as { summary?: string }).summary;
        await client.session.switchModel({ sessionID: session.id, model: { providerID: "openai", id: "mock-model" } });
        const rebuildAfterFold = await turn("Switching back rebuilds the prefix again.");
        record("rebuild after fold", rebuildAfterFold);
        console.log("ISSUE886_MCP_TOGGLE_EVIDENCE", JSON.stringify({
            version: hostVersion, root: fixture.root, endConnected,
            rows: rows.map(row => ({ id: row.id, sources: row.metadata?.instructionSources,
                chars: row.text.length, mcp: row.text.slice(row.text.lastIndexOf("\n\n") + 2, row.text.lastIndexOf("\n\n") + 120) })),
            catalogCopiesServed: served, postCompact,
        }));
        expect(rows).toHaveLength(6);
        for (const [index, row] of rows.entries()) {
            expect(row.metadata?.instructionSources).toEqual(["core/codemode", "core/mcp-guidance"]);
            expect(row.text).toStartWith(deltas
                ? `${deltaHeader}\n\n${index % 2 === 0 ? removalHeading : additionHeading}`
                : `${replacementCatalog}\n\n# Code Mode\n`);
            expect(row.text.slice(row.text.lastIndexOf("\n\n") + 2)).toStartWith(index % 2 === 0
                ? "Instructions for the following MCP servers are no longer available: toggle."
                : "New MCP server instructions are available in addition to those previously listed:\n  <server name=\"toggle\">");
        }
        // Before the rebuild every row is served, so each change adds a copy.
        expect([0, 1, 2, 3, 4, 5].map(i => served[`toggle ${i}`])).toEqual([1, 2, 3, 4, 5, 6]);
        const lateToggles = Array.from({ length: toggles - 8 }, (_, k) => `toggle ${8 + k}`);
        if (deltas) {
            // OpenCode 2.3+ supplies an initial catalog and then ordered deltas.
            // A rebuild cannot safely retire the prior deltas like complete catalogs.
            expect(allDeltas).toHaveLength(toggles);
            for (let i = 0; i < toggles; i++) expect(updates[`toggle ${i}`]).toEqual(allDeltas.slice(0, i + 1));
            expect(updates["model switch rebuild"]).toEqual(allDeltas.slice(0, 6));
            expect(updates["after flush"]).toEqual(allDeltas.slice(0, 8));
        } else {
            // Rebuilds keep only the latest full restatement; later changes append.
            expect(served["model switch rebuild"]).toBe(1);
            expect([served["toggle 6"], served["toggle 7"]]).toEqual([2, 3]);
            expect(served["after flush"]).toBe(1);
            expect(lateToggles.map(key => served[key])).toEqual(lateToggles.map((_, k) => k + 2));
        }
        // A completed checkpoint restates every instruction source in the host's
        // new baseline: the Code Mode catalog, each connected server's guidance,
        // and nothing of a server that is no longer connected. Every update row
        // stored before it is therefore redundant and none is sent, before and
        // after the next rebuild. (Up to 0.49.96 the newest full restatement, or
        // the deltas after the summary, were sent again next to that baseline.)
        for (const [key, request] of [["after host fold", afterFold], ["rebuild after fold", rebuildAfterFold]] as const) {
            if (deltas) expect(updates[key]).toEqual([]);
            else expect(served[key]).toBe(0);
            const body = wire(request.body);
            for (const notice of [deltaHeader, replacementCatalog,
                "Instructions for the following MCP servers are no longer available",
                "New MCP server instructions are available in addition to those previously listed",
                additionHeading, removalHeading])
                expect(body).not.toContain(notice);
            expect(body).toContain("# Code Mode");
            expect(body).toContain("STABLE_SERVER_GUIDANCE");
            // Starting in OpenCode 2.4.5, the catalog lists each fixture server and its tool count instead of expanding its tools inline.
            const developer = (request.body.input as Array<{ role?: string; content?: string }>)
                .filter(({ role }) => role === "developer").map(({ content }) => content).join("\n");
            const packedToggleListed = /^- toggle(?:$| \/\/ | \(more: search\))/m.test(developer);
            if (packedCatalog) {
                expect(developer).toMatch(/^- stable(?:$| \/\/ | \(more: search\))/m);
                expect(packedToggleListed).toBe(endConnected);
            } else if (catalogShowsNamespaceCounts) {
                expect(body).toContain("- stable (60 tools, none shown)");
                expect(body.includes("- toggle (1 tool, none shown)")).toBe(endConnected);
            } else {
                expect(body).toContain("lookup_00");
            }
            // The catalog lists the toggle server's tool: with its description
            // on hosts that show it, as a namespace entry where the catalog is
            // partial ("- toggle (1 tool, none shown)" on 2.4.3).
            const toggleTool = packedCatalog ? packedToggleListed
                : body.includes("Probe the toggling fixture server") || body.includes("- toggle (");
            if (endConnected) {
                expect(body).toContain("TOGGLE_SERVER_GUIDANCE");
                expect(toggleTool).toBe(true);
            } else {
                expect(body).not.toContain("TOGGLE_SERVER_GUIDANCE");
                expect(toggleTool).toBe(false);
            }
        }
        // The manual /compact moved the published history into the frozen head,
        // so the pass after it serves a new head on every version. That rebuild
        // is the ride the catalog retirement lands on. It does not depend on
        // whether OpenCode also changed its system prompt after compacting
        // (fold reason system_hash on some 2.0.22 and 2.1.0 runs).
        expect(postCompact).toMatchObject({ rebuilt: true, ride: "hardFold", headChanged: "true" });
        // The host stores Magic Context's fixed note as the checkpoint summary; the
        // request serves Magic Context's own history instead of that note.
        expect(storedSummary).toBe(CHECKPOINT_NOTE);
        expect(wire(afterFold.body.input)).not.toContain(CHECKPOINT_NOTE);
        expect(wire(afterFold.body.input)).toContain("HIST_SUMMARY");
    } finally { source.close(); await host.stop(); }
}, 240000);
}
