import { expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { cpSync, mkdtempSync, readFileSync, rmSync, statSync, utimesSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { OpenCode } from "@opencode/client";
import { Database } from "../../../plugin/src/shared/sqlite";
import { CHECKPOINT_NOTE } from "../../../plugin/src/v2/fold/summary";
import { V2StoreReader } from "../../../plugin/src/v2/store-reader";
import { repeatIfDayChanged } from "../../src/day-change";
import { MockProvider } from "../../src/mock-provider/server";
import { expectedOpenCode2Version } from "../../src/opencode2-runner/cli-resolution";
import {
    inspectOpenFiles,
    isolation,
    spawnOpencode2,
    waitForOpenCode2Observation,
    waitForPluginActive,
} from "../../src/opencode2-runner/spawn";

// One session, served three ways from the same stored snapshot: without a host
// checkpoint, with an automatic idle checkpoint, and with a manual /compact.
// Every checkpoint Magic Context answers stores the fixed note, and the provider
// receives the same bytes on every turn of every branch, including the first
// turn after a host restart.
const TURNS = [
    "establish the managed baseline",
    "warm continuation before the checkpoint",
    "first continuation after the checkpoint",
    "first continuation after a host restart",
];
type Branch = "control" | "automatic" | "manual";

test("OpenCode 2 checkpoints store the note while every request stays byte-identical across the fold and a restart", async () => {
    const fixture = isolation();
    // Project docs give the history head real content, which automatic folding requires.
    writeFileSync(
        join(fixture.cwd, "ARCHITECTURE.md"),
        "# Architecture\n\nA small service that answers deterministic replies.\n",
    );
    const mock = new MockProvider();
    const provider = await mock.start();
    mock.setDefault({ text: "deterministic reply", usage: { input_tokens: 100, output_tokens: 10 } });
    const options = {
        existingIsolation: fixture,
        existingMock: { mock, baseURL: provider.baseURL },
        compactionAuto: false,
        modelContextLimit: 200000,
        modelOutputLimit: 1024,
        magicContextConfig: {
            cache_ttl: "never",
            temporal_awareness: false,
            historian: { disable: true },
            dreamer: { disable: true },
            memory: { enabled: false },
        },
    };
    const configPath = join(fixture.env.XDG_CONFIG_HOME!, "cortexkit", "magic-context.jsonc");
    const setCacheTtl = (cache_ttl: string) => {
        const { mtimeMs } = statSync(configPath);
        writeFileSync(configPath, JSON.stringify({ ...JSON.parse(readFileSync(configPath, "utf8")), cache_ttl }));
        // Guarantee that the live config reader observes the edit even if both
        // writes land in the same filesystem timestamp tick.
        utimesSync(configPath, mtimeMs / 1000 + 2, mtimeMs / 1000 + 2);
    };
    const dbPath = join(fixture.env.XDG_DATA_HOME!, "opencode", fixture.env.OPENCODE_DB!);
    const snapshot = mkdtempSync(join(dirname(fixture.root), "mc-opencode2-note-snapshot-"));
    let host: Awaited<ReturnType<typeof spawnOpencode2>> | undefined;
    const clientFor = () =>
        OpenCode.make({
            baseUrl: host!.url,
            headers: { authorization: `Basic ${btoa(`opencode:${host!.password}`)}` },
        });
    const boot = async () => {
        host = await spawnOpencode2(options);
        expect(host.version).toBe(expectedOpenCode2Version());
        const client = clientFor();
        await waitForPluginActive(client, fixture.cwd);
        const paths = inspectOpenFiles(host.pid!, fixture.root, host.env).filter((path) =>
            /\.db(?:-wal|-shm)?$/.test(path),
        );
        expect(paths.length).toBeGreaterThan(0);
        expect(paths.every((path) => path.startsWith(`${fixture.root}/`))).toBe(true);
        return client;
    };
    const checkpoints = (sessionID: string) => {
        const db = new Database(dbPath, { readonly: true });
        try {
            db.exec("PRAGMA busy_timeout = 5000");
            return (
                db
                    .prepare(
                        "SELECT data FROM session_message WHERE session_id=? AND type='compaction' ORDER BY seq",
                    )
                    .all(sessionID) as Array<{ data: string }>
            ).map((row) => JSON.parse(row.data) as { status?: string; summary?: string; reason?: string });
        } finally {
            db.close();
        }
    };
    const evidence: Record<string, unknown> = {};
    try {
        let client = await boot();
        const sessionID = (
            await client.session.create({
                title: "checkpoint note",
                location: { directory: fixture.cwd },
                model: { providerID: "openai", id: "mock-model" },
            })
        ).id;
        await host!.stopHost();
        cpSync(fixture.root, snapshot, { recursive: true });
        // OpenCode 2 adds a "Today's date is now" message to the first request
        // of a new calendar day, so the branches compare only when all three ran
        // on one day. Each branch starts from the snapshot, so a repeat is clean.
        const wire = await repeatIfDayChanged(async () => {
            const served: Record<Branch, string[]> = { control: [], automatic: [], manual: [] };
            for (const branch of ["control", "automatic", "manual"] as const) {
                rmSync(fixture.root, { recursive: true, force: true });
                cpSync(snapshot, fixture.root, { recursive: true });
                // Only the automatic branch lets the idle policy nominate a checkpoint.
                fixture.env.MC_OC2_HOST_FOLD_ROWS = branch === "automatic" ? "1" : "0";
                mock.script(
                    TURNS.map((_, n) => ({
                        openaiOutput: [
                            {
                                type: "message",
                                id: `msg_checkpoint_note_turn_${n}`,
                                role: "assistant",
                                content: [
                                    {
                                        type: "output_text",
                                        text: "deterministic reply",
                                        annotations: [],
                                        logprobs: [],
                                    },
                                ],
                            },
                        ],
                        usage: { input_tokens: 100, output_tokens: 10 },
                    })),
                );
                client = await boot();
                const waitForCheckpoint = () => waitForOpenCode2Observation(host!, `${branch} checkpoint completion for ${sessionID}`, () =>
                    checkpoints(sessionID).find((row) => row.status === "completed"));
                for (const [index, text] of TURNS.entries()) {
                    if (index === 1) {
                        // Only the second response window is eligible for an idle
                        // checkpoint. Zero TTL exercises natural admission without
                        // waiting out a production cache lifetime.
                        setCacheTtl("0");
                    }
                    if (index === 2) {
                        if (branch === "manual") {
                            await client.session.compact({ sessionID });
                            await client.session.wait(
                                { sessionID },
                                { signal: AbortSignal.timeout(60000) },
                            );
                        }
                        if (branch !== "control") await waitForCheckpoint();
                        setCacheTtl("never");
                    }
                    if (index === 3) {
                        await host!.stopHost();
                        client = await boot();
                    }
                    const offset = mock.requests().length;
                    await client.session.prompt({ sessionID, text });
                    await client.session.wait({ sessionID }, { signal: AbortSignal.timeout(60000) });
                    const requests = mock.requests().slice(offset);
                    expect(requests.length).toBe(1);
                    served[branch].push(requests[0]!.rawBody!);
                }
                const stored = checkpoints(sessionID);
                evidence[branch] = {
                    checkpoints: stored.map((row) => ({
                        status: row.status,
                        reason: row.reason,
                        summary: row.summary,
                    })),
                    requests: served[branch].map((body) => ({
                        bytes: Buffer.byteLength(body),
                        sha256: createHash("sha256").update(body).digest("hex"),
                    })),
                };
                if (branch === "control") expect(stored).toEqual([]);
                else {
                    const completed = stored.filter((row) => row.status === "completed");
                    expect(completed).toHaveLength(1);
                    expect(completed[0]!.summary).toBe(CHECKPOINT_NOTE);
                    if (branch === "manual") expect(completed[0]!.reason).toBe("manual");
                }
                for (const body of served[branch]) expect(body).not.toContain(CHECKPOINT_NOTE);
                await host!.stopHost();
            }
            return served;
        });
        console.log(
            `CHECKPOINT_NOTE_EVIDENCE ${JSON.stringify({ version: host!.version, root: fixture.root, evidence })}`,
        );
        for (const branch of ["automatic", "manual"] as const)
            for (const [index, body] of wire[branch].entries())
                expect(body, `${branch} turn ${index}`).toBe(wire.control[index]!);
    } finally {
        await host?.stopHost();
        await mock.stop();
        rmSync(snapshot, { recursive: true, force: true });
        rmSync(fixture.root, { recursive: true, force: true });
    }
}, 300000);

test("OpenCode 2 replaces old project instruction updates with the checkpoint system baseline", async () => {
    const fixture = isolation();
    writeFileSync(join(fixture.cwd, "AGENTS.md"), "Rule: PROJECT_RULE_ALPHA.\n");
    const host = await spawnOpencode2({
        existingIsolation: fixture,
        compactionAuto: false,
        modelContextLimit: 200_000,
        modelOutputLimit: 1_024,
        magicContextConfig: {
            cache_ttl: "never",
            temporal_awareness: false,
            historian: { disable: true },
            dreamer: { disable: true },
            memory: { enabled: false },
        },
    });
    try {
        expect(host.version).toBe(expectedOpenCode2Version());
        const client = OpenCode.make({
            baseUrl: host.url,
            headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
        });
        await waitForPluginActive(client, host.cwd);
        host.mock.setDefault({
            text: "Deterministic answer.",
            usage: { input_tokens: 100, output_tokens: 10 },
        });
        const create = (title: string) =>
            client.session.create({
                title,
                location: { directory: fixture.cwd },
                model: { providerID: "openai", id: "mock-model" },
            });
        const session = await create("Checkpoint instruction epoch");
        const probe = await create("Instruction edit observer");
        const turn = async (
            sessionID: string,
            text: string,
            signal = AbortSignal.timeout(30_000),
        ) => {
            const offset = host.mock.requests().length;
            await client.session.prompt({ sessionID, text }, { signal });
            await client.session.wait({ sessionID }, { signal });
            const requests = host.mock.requests().slice(offset);
            expect(requests).toHaveLength(1);
            return requests[0]!.body;
        };
        await turn(session.id, "Prime the original instructions.");
        await turn(probe.id, "Prime the observer.");
        const dbPath = join(fixture.env.XDG_DATA_HOME!, "opencode", fixture.env.OPENCODE_DB!);
        const reader = new V2StoreReader(dbPath);
        try {
            for (const marker of ["PROJECT_RULE_BRAVO", "PROJECT_RULE_CHARLIE"]) {
                writeFileSync(join(fixture.cwd, "AGENTS.md"), `Rule: ${marker}.\n`);
                const signal = AbortSignal.timeout(15_000);
                do {
                    await turn(probe.id, "Observe the instruction file edit.", signal);
                } while (
                    !reader.instructionRowsThrough(probe.id, reader.latestSequence(probe.id))
                        .some((row) => row.data.text?.includes(marker))
                );
                const request = await turn(session.id, `Review project instructions ${marker.slice(-2)}.`);
                expect((request.input as unknown[]).map((item) => JSON.stringify(item)).some(
                    (item) => item.includes("The instructions changed:") && item.includes(marker),
                )).toBe(true);
            }
            await client.session.compact({ sessionID: session.id });
            await client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(30_000) });
            expect(reader.latestCompaction(session.id)?.data.status).toBe("completed");
            for (const text of ["First request after the checkpoint.", "Warm request after the checkpoint."]) {
                const body = await turn(session.id, text);
                expect(JSON.stringify(body)).toContain("PROJECT_RULE_CHARLIE");
                expect(JSON.stringify(body)).not.toContain("PROJECT_RULE_BRAVO");
                expect(JSON.stringify(body)).not.toContain("The instructions changed:");
            }
            const paths = inspectOpenFiles(host.pid!, fixture.root, host.env).filter(
                (path) => /\.db(?:-wal|-shm)?$/.test(path),
            );
            expect(paths.length).toBeGreaterThan(0);
            expect(paths.every((path) => path.startsWith(`${fixture.root}/`))).toBe(true);
            console.log(
                `checkpoint epoch OpenCode ${host.version}: pid=${host.pid} throwaway databases=${JSON.stringify([...new Set(paths)])}`,
            );
        } finally {
            reader.close();
        }
    } finally {
        await host.stop();
    }
}, 120_000);
