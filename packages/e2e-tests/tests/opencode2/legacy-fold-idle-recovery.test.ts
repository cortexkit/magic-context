import { expect, test } from "bun:test";
import {
    mkdirSync,
    mkdtempSync,
    readFileSync,
    rmSync,
    statSync,
    utimesSync,
    writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import { Database } from "../../../plugin/src/shared/sqlite";
import { foldDigest } from "../../../plugin/src/v2/fold/owner";
import { CHECKPOINT_NOTE } from "../../../plugin/src/v2/fold/summary";
import { V2StoreReader } from "../../../plugin/src/v2/store-reader";
import { MockProvider } from "../../src/mock-provider/server";
import { expectedOpenCode2Version } from "../../src/opencode2-runner/cli-resolution";
import {
    inspectOpenFiles,
    isolation,
    spawnOpencode2,
    waitForOpenCode2Observation,
    waitForPluginActive,
} from "../../src/opencode2-runner/spawn";
import { e2eTempRoot } from "../../src/root-environment";

const version = expectedOpenCode2Version();
const REFUSAL =
    "v3 host fold: refused: no usable host replay boundary; waiting for a permitted rebuild";
const RETAINED = "Retained history from the first ten turns.";

async function installRelease(fixture: ReturnType<typeof isolation>, release: string) {
    const cwd = join(fixture.root, "releases", release);
    const packageName = "@cortexkit/opencode-magic-context";
    mkdirSync(cwd, { recursive: true });
    writeFileSync(join(cwd, "package.json"), '{"private":true}');
    const install = Bun.spawn(
        [process.execPath, "add", "--ignore-scripts", "--exact", `${packageName}@${release}`],
        {
            cwd,
            env: { ...fixture.env, TMPDIR: fixture.root },
            signal: AbortSignal.timeout(90_000),
            stdout: "pipe",
            stderr: "pipe",
        },
    );
    const [exit, stdout, stderr] = await Promise.all([
        install.exited,
        new Response(install.stdout).text(),
        new Response(install.stderr).text(),
    ]);
    if (exit !== 0)
        throw new Error(`Could not install ${packageName}@${release}:\n${stdout}\n${stderr}`);
    return join(cwd, "node_modules", packageName);
}

test.skipIf(version !== "2.4.5" && version !== "2.4.6")(
    "a served fold/v1-only checkpoint recovers on the next expired idle window without /compact",
    async () => {
        const base = join(e2eTempRoot(), "magic-context");
        mkdirSync(base, { recursive: true });
        const fixture = isolation(mkdtempSync(join(base, "legacy-fold-idle-")));
        const hostPath = join(fixture.env.XDG_DATA_HOME!, "opencode", fixture.env.OPENCODE_DB!);
        const contextPath = join(fixture.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db");
        const configPath = join(fixture.env.XDG_CONFIG_HOME!, "cortexkit", "magic-context.jsonc");
        const mock = new MockProvider();
        const provider = await mock.start();
        mock.setDefault({
            text: "deterministic reply",
            usage: { input_tokens: 100, output_tokens: 10 },
        });
        let host: Awaited<ReturnType<typeof spawnOpencode2>> | undefined;
        const samples: Array<{ phase: string; pid: number; paths: string[] }> = [];
        const boot = async (magicContextPlugin?: string) => {
            host = await spawnOpencode2({
                existingIsolation: fixture,
                existingMock: { mock, baseURL: provider.baseURL },
                magicContextPlugin,
                // The old release must create and migrate its own schema.
                prepareContextDatabase: false,
                compactionAuto: false,
                modelContextLimit: 200_000,
                modelOutputLimit: 1024,
                magicContextConfig: {
                    cache_ttl: "never",
                    temporal_awareness: false,
                    historian: { disable: true },
                    dreamer: { disable: true },
                    memory: { enabled: false },
                },
            });
            expect(host.version).toBe(version);
            const client = OpenCode.make({
                baseUrl: host.url,
                headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
            });
            await waitForPluginActive(client, fixture.cwd);
            return client;
        };
        const sample = (phase: string) => {
            const pid = host!.pid!;
            const paths = [...new Set(inspectOpenFiles(pid, fixture.root, host!.env))].filter(
                (path) => /\.db(?:-wal|-shm)?$/.test(path),
            );
            expect(paths).toContain(hostPath);
            expect(paths).toContain(contextPath);
            expect(paths.every((path) => path.startsWith(`${fixture.root}/`))).toBe(true);
            samples.push({ phase, pid, paths });
        };
        const read = <T>(inspect: (reader: V2StoreReader) => T): T => {
            const reader = new V2StoreReader(hostPath);
            try {
                return inspect(reader);
            } finally {
                reader.close();
            }
        };
        const receipts = (sessionID: string) => {
            const db = new Database(hostPath, { readonly: true });
            try {
                db.exec("PRAGMA busy_timeout = 5000");
                const kinds = [
                    "fold/v1",
                    "native-fold/v2",
                    "native-fold/v3",
                    "native-fold-state/v3",
                ];
                const query = db.prepare("SELECT value FROM kv WHERE key LIKE ?");
                return Object.fromEntries(
                    kinds.flatMap((kind) => {
                        const row = query.get(`%:${kind}/${sessionID}`) as { value: string } | null;
                        return row ? [[kind, row.value]] : [];
                    }),
                );
            } finally {
                db.close();
            }
        };
        const expireCache = () => {
            const { mtimeMs } = statSync(configPath);
            writeFileSync(
                configPath,
                JSON.stringify({ ...JSON.parse(readFileSync(configPath, "utf8")), cache_ttl: "0" }),
            );
            // Advance mtime even when both writes land in the same timestamp tick.
            utimesSync(configPath, mtimeMs / 1000 + 2, mtimeMs / 1000 + 2);
        };
        try {
            const precursor = await installRelease(fixture, "0.49.34");
            const writer = await installRelease(fixture, "0.49.35");
            const beforeFix = await installRelease(fixture, "0.49.129");
            fixture.env.MC_OC2_HOST_FOLD_ROWS = "0";
            let client = await boot(precursor);
            const { id: sessionID } = await client.session.create({
                title: "legacy fold recovery",
                location: { directory: fixture.cwd },
                model: { providerID: "openai", id: "mock-model" },
            });
            const wait = () =>
                client.session.wait({ sessionID }, { signal: AbortSignal.timeout(60_000) });
            const turn = async (text: string) => {
                const offset = mock.requests().length;
                await client.session.prompt({ sessionID, text });
                await wait();
                const requests = mock.requests().slice(offset);
                expect(requests).toHaveLength(1);
                expect(requests[0]!.rawBody).toContain(text);
                return requests[0]!.rawBody!;
            };
            for (let i = 1; i <= 10; i++) await turn(`old turn ${i}`);
            sample("raw history");
            await host!.stopHost();
            expect(receipts(sessionID)).toEqual({});

            // Seed only the summary that the historian would have stored. The
            // real host and released plugin must write the checkpoint and fold/v1 record.
            const conversation = read((reader) => reader.history(sessionID)).filter(
                ({ type }) => type === "user" || type === "assistant",
            );
            expect(conversation).toHaveLength(20);
            const db = new Database(contextPath);
            try {
                db.exec("PRAGMA busy_timeout = 5000");
                db.prepare(`INSERT INTO compartments
                    (session_id, sequence, start_message, end_message, start_message_id, end_message_id,
                     title, content, p1, created_at, harness)
                    VALUES (?, 1, 1, 20, ?, ?, 'Retained history', ?, ?, ?, 'opencode2')`).run(
                    sessionID,
                    conversation[0]!.id,
                    conversation[19]!.id,
                    RETAINED,
                    RETAINED,
                    Date.now(),
                );
            } finally {
                db.close();
            }
            client = await boot(writer);
            // Compact before the first context pass on the writer can capture V3 replay.
            await client.session.compact({ sessionID });
            await wait();
            for (let i = 1; i <= 5; i++) await turn(`legacy checkpoint tail ${i}`);
            sample("legacy checkpoint writer");
            const cut = () => read((reader) => reader.latestCompaction(sessionID));
            const legacyCut = cut()!;
            expect(legacyCut.data.reason).toBe("manual");
            expect(legacyCut.data.summary).toContain(RETAINED);
            const legacy = receipts(sessionID);
            expect(Object.keys(legacy)).toEqual(["fold/v1"]);
            expect(JSON.parse(legacy["fold/v1"]!)).toMatchObject({
                cutSeq: legacyCut.seq,
                rendered: { id: legacyCut.id },
                submittedSha: foldDigest(legacyCut.data.summary!),
            });
            expect(
                read((reader) => reader.storedRowsAfter(sessionID, legacyCut.seq)),
            ).toBeGreaterThanOrEqual(5);
            await host!.stopHost();

            fixture.env.MC_OC2_HOST_FOLD_ROWS = "5";
            client = await boot(beforeFix);
            expireCache();
            for (let i = 1; i <= 3; i++) {
                const offset = host!.pluginLog().length;
                expect(await turn(`pre-fix idle window ${i}`)).toContain(
                    "<conversation-checkpoint>",
                );
                await waitForOpenCode2Observation(
                    host!,
                    `pre-fix refusal ${i}`,
                    () =>
                        host!.pluginLog().slice(offset).includes(`[${sessionID}] ${REFUSAL}`) ||
                        undefined,
                );
                expect(cut()).toEqual(legacyCut);
                expect(receipts(sessionID)).toEqual(legacy);
            }
            sample("pre-fix refusal control");
            await host!.stopHost();

            client = await boot();
            expect(await turn("serve the legacy carrier before expiry")).toContain(
                "<conversation-checkpoint>",
            );
            expect(cut()).toEqual(legacyCut);
            expect(receipts(sessionID)).toEqual(legacy);
            const offset = host!.pluginLog().length;
            expireCache();
            const requestOffset = mock.requests().length;
            expect(await turn("expire the served legacy carrier")).toContain(
                "<conversation-checkpoint>",
            );
            // Observe settlement as well as both receipts: a prepared or failed row
            // must not count as a checkpoint, nor should a host model summarize it.
            const outcome = await waitForOpenCode2Observation(
                host!,
                "idle recovery checkpoint completion",
                () => {
                    const lines = host!.pluginLog().slice(offset).split("\n");
                    return lines.find(
                        (line) =>
                            line.includes(`[${sessionID}]`) &&
                            (line.includes("status=completed") ||
                                line.includes(REFUSAL) ||
                                line.includes("legacy checkpoint recovery failed:")),
                    );
                },
            );
            expect(outcome).toContain("status=completed");
            expect(mock.requests().length).toBe(requestOffset + 1);
            expect(host!.pluginLog().slice(offset)).not.toContain(REFUSAL);
            const recovered = cut()!;
            expect(recovered.seq).toBeGreaterThan(legacyCut.seq);
            expect(recovered.id).toMatch(/^msg_mc_fold_/);
            expect(recovered.data.summary).toBe(CHECKPOINT_NOTE);
            const after = receipts(sessionID);
            expect(Object.keys(after)).toEqual([
                "fold/v1",
                "native-fold/v3",
                "native-fold-state/v3",
            ]);
            expect(JSON.parse(JSON.parse(after["native-fold/v3"]!).payload).proof.admissionID).toBe(
                recovered.id,
            );
            const next = await turn("continue after automatic recovery");
            expect(next).toContain(RETAINED);
            expect(next.split("legacy checkpoint tail 5")).toHaveLength(2);
            sample("recovered by idle policy");
        } finally {
            try {
                await host?.stopHost();
            } finally {
                await mock.stop();
                console.log(
                    `LEGACY_IDLE_FOLD_ISOLATION ${JSON.stringify({ version, root: fixture.root, samples })}`,
                );
                rmSync(fixture.root, { recursive: true, force: true });
            }
        }
    },
    420_000,
);
