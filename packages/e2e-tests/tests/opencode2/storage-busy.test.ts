import type { Database } from "bun:sqlite";
import { openTestDb } from "../../src/test-db";
import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import { STORAGE_BUSY_MESSAGE } from "../../../plugin/src/hooks/magic-context/storage-busy-refusal";
import { startGatedSqliteWriteLocker } from "../../../plugin/src/shared/sqlite-write-locker-test-support";
import { CLI, assertOpenPaths, inspectOpenFiles, isolation, spawnOpencode2, waitForPluginActive } from "../../src/opencode2-runner/spawn";
import { idleAfter, storageWatchdog, waitForStoragePhase } from "./storage-observations.fixture";

for (const releaseAfterBusy of [true, false]) {
    test(`OpenCode 2 real write lock ${releaseAfterBusy ? "retries after SQLite reports BUSY and the holder releases" : "refuses visibly while the writer stays held, without a raw provider request"}`, async () => {
        const fixture = isolation();
        const version = spawnSync(CLI, ["--version"], { env: fixture.env, cwd: fixture.cwd, encoding: "utf8" });
        expect(version.status).toBe(0);
        console.info(`storage-busy CLI=${CLI} version=${version.stdout.trim()}`);
        const logPath = join(fixture.root, "magic-context.log");
        fixture.env.MAGIC_CONTEXT_LOG_PATH = logPath;
        const probe = join(fixture.root, "busy-probe");
        mkdirSync(probe);
        const ready = join(fixture.root, "context-ready");
        const locked = join(fixture.root, "lock-ready");
        const busy = join(fixture.root, "writer-busy");
        const dbPath = join(fixture.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db");
        // Start contention at the context boundary, not in unrelated session-created writers.
        writeFileSync(join(probe, "server.js"), `
            import mc from ${JSON.stringify(new URL("../../../plugin/dist/v2/server.js", import.meta.url).pathname)};
            import { openTestDb } from ${JSON.stringify(new URL("../../src/test-db.ts", import.meta.url).pathname)};
            import { observeSqliteBusy } from ${JSON.stringify(new URL("../../../plugin/src/shared/sqlite-busy-test-support.ts", import.meta.url).pathname)};
            import { AsyncLocalStorage } from 'node:async_hooks';
            import { existsSync, writeFileSync } from 'node:fs';
            export default { id: 'opencode-magic-context', async setup(context) {
                let armed = true;
                let transientLocker;
                const measuredTurn = new AsyncLocalStorage();
                const observation = ${releaseAfterBusy} ? observeSqliteBusy(
                    (sql, method, db) => measuredTurn.getStore() && transientLocker && db !== transientLocker
                        && sql === "BEGIN IMMEDIATE" && method === "exec",
                    undefined,
                    () => {
                        transientLocker.exec("ROLLBACK");
                        transientLocker.close();
                        transientLocker = undefined;
                        writeFileSync(${JSON.stringify(busy)}, 'released after native BUSY');
                    },
                ) : undefined;
                const session = new Proxy(context.session, { get(target, key) {
                    if (key !== 'hook') return Reflect.get(target, key);
                    return (name, callback) => target.hook(name, async draft => {
                        if (name === 'context' && armed && callback.toString().includes('runManagedContext')) {
                            armed = false;
                            writeFileSync(${JSON.stringify(ready)}, 'ready');
                            while (!existsSync(${JSON.stringify(locked)})) await new Promise(resolve => setTimeout(resolve, 20));
                            if (${releaseAfterBusy}) {
                                transientLocker = openTestDb(${JSON.stringify(dbPath)});
                                transientLocker.exec("BEGIN IMMEDIATE");
                            }
                            try { return await measuredTurn.run(true, () => callback(draft)); }
                            finally {
                                transientLocker?.close();
                                transientLocker = undefined;
                                observation?.restore();
                            }
                        }
                        return callback(draft);
                    });
                }});
                return mc.setup(new Proxy(context, { get(target, key) { return key === 'session' ? session : Reflect.get(target, key); } }));
            }};
        `);
        const host = await spawnOpencode2({ existingIsolation: fixture, includeMagicContext: false, probePlugin: probe, magicContextConfig: {
            dreamer: { disable: true }, memory: { enabled: false }, historian: { disable: true },
        } });
        let locker: Awaited<ReturnType<typeof startGatedSqliteWriteLocker>> | undefined;
        try {
            const client = OpenCode.make({ baseUrl: host.url, headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` } });
            const session = await client.session.create({ location: { directory: host.cwd }, model: { providerID: "openai", id: "mock-model" } });
            await waitForPluginActive(client, host.cwd);
            // The host can also ask its separate title model about a new session.
            const requestsForTurn = () => host.mock.requests().filter(request => request.body.model === "mock-model");
            const text = "STORAGE-BUSY-WRITER-ADMISSION";
            const prompt = client.session.prompt({ sessionID: session.id, text });
            void prompt.catch(() => {});
            await waitForStoragePhase(host, "context hook to reach the writer gate", () => existsSync(ready) || undefined);
            if (!releaseAfterBusy)
                locker = await storageWatchdog(host, "external SQLite writer to become held", () => startGatedSqliteWriteLocker(dbPath));
            const databases = inspectOpenFiles(host.pid!, fixture.root, fixture.env).filter(path => /\.db(?:-wal|-shm)?$/.test(path));
            expect(databases).toContain(dbPath);
            expect(databases.every(path => path.startsWith(`${fixture.root}/`))).toBe(true);
            console.info(`storage-busy lsof pid=${host.pid} root=${fixture.root} databases=${JSON.stringify(databases)}`);
            expect(requestsForTurn()).toEqual([]);
            writeFileSync(locked, "locked");
            const rows = () => {
                const db = openTestDb(join(fixture.env.XDG_DATA_HOME!, "opencode", fixture.env.OPENCODE_DB!), { readonly: true });
                try { return db.prepare("SELECT id,type,data FROM session_message WHERE session_id=? ORDER BY seq").all(session.id) as {id: string; type: string; data: string}[]; }
                finally { db.close(); }
            };
            const sent = await storageWatchdog(host, "host acknowledgement of the contended prompt", () => prompt);
            const idle = await waitForStoragePhase(host, "terminal row for the contended prompt", () => idleAfter(rows(), sent.id));
            if (releaseAfterBusy) {
                // shared/storage-busy.test.ts proves the retry budget on a controlled clock.
                // Here the second connection releases only after the actual native BUSY.
                expect(existsSync(busy)).toBe(true);
                expect(JSON.parse(idle.data).outcome).toBe("succeeded");
                const requests = requestsForTurn();
                expect(requests).toHaveLength(1);
                expect(requests[0]?.rawBody).toContain(text);
                expect(requests[0]?.rawBody).toContain("<session-history>");
            } else {
                expect(JSON.parse(idle.data).outcome).toBe("interrupted");
                const notice = await waitForStoragePhase(host, "persisted storage-busy refusal notice", () =>
                    rows().find(row => row.type === "synthetic" && row.data.includes(STORAGE_BUSY_MESSAGE)));
                await waitForStoragePhase(host, "storage-busy notice wake to become idle", () => idleAfter(rows(), notice.id));
                const log = await waitForStoragePhase(host, "flushed storage-busy refusal", () => {
                    const content = host.pluginLog();
                    return content.includes("storage-busy refusal stage=") ? content : undefined;
                });
                expect(log).toContain("database is locked");
                expect(requestsForTurn()).toEqual([]);
                console.info(`storage-busy refusal shown in host: ${STORAGE_BUSY_MESSAGE}`);
                locker!.release();
                expect(await locker!.exited).toBe(0);
                const resumed = "STORAGE-BUSY-AFTER-WRITER-RELEASE";
                const next = await storageWatchdog(host, "host acknowledgement after the writer released", (signal) =>
                    client.session.prompt({ sessionID: session.id, text: resumed }, { signal }));
                const completed = await waitForStoragePhase(host, "terminal row after the writer released", () => idleAfter(rows(), next.id));
                expect(JSON.parse(completed.data).outcome).toBe("succeeded");
                const requests = requestsForTurn();
                expect(requests).toHaveLength(1);
                expect(requests[0]?.rawBody).toContain(resumed);
                expect(requests[0]?.rawBody).toContain("<session-history>");
            }
        } catch (error) {
            console.error(`storage-busy fixture ${fixture.root}; original error:`, error);
            console.error(`storage-busy host stderr:\n${host.stderr()}`);
            console.error(`storage-busy host stdout:\n${host.stdout()}`);
            console.error(`storage-busy expected Magic Context log ${logPath}:\n${existsSync(logPath) ? readFileSync(logPath, "utf8") : "(missing)"}`);
            throw error;
        } finally {
            locker?.release();
            await locker?.exited;
            await host.stop();
        }
    }, 360_000);
}


const pixel = Buffer.from(
    "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000d4944415478da63fccfc0500f000485018084a98c210000000049454e44ae426082",
    "hex",
).toString("base64");

test.each([
    ["OpenCode 2 busy LKG replays the exact served prefix and system together", undefined],
    ["OpenCode 2 busy LKG replays the exact served prefix containing an image", pixel],
] as const)("%s", async (_name, image) => {
    const fixture = isolation();
    const version = spawnSync(CLI, ["--version"], { env: fixture.env, cwd: fixture.cwd, encoding: "utf8" });
    expect(version.status).toBe(0);
    console.info(`storage-busy CLI=${CLI} version=${version.stdout.trim()}`);
    const logPath = join(fixture.root, "magic-context.log");
    fixture.env.MAGIC_CONTEXT_LOG_PATH = logPath;
    const probe = join(fixture.root, "lkg-probe");
    mkdirSync(probe);
    const ready = join(fixture.root, "context-ready");
    const locked = join(fixture.root, "lock-ready");
    const trace = join(fixture.root, "served.jsonl");
    writeFileSync(join(probe, "server.js"), `
        import mc from ${JSON.stringify(new URL("../../../plugin/dist/v2/server.js", import.meta.url).pathname)};
        import { appendFileSync, existsSync, writeFileSync } from 'node:fs';
        export default { id: 'opencode-magic-context', async setup(context) {
            let seen = 0;
            const session = new Proxy(context.session, { get(target, key) {
                if (key !== 'hook') return Reflect.get(target, key);
                return (name, callback) => target.hook(name, async draft => {
                    if (name !== 'context' || !callback.toString().includes('runManagedContext')) return callback(draft);
                    if (++seen === 2) {
                        writeFileSync(${JSON.stringify(ready)}, 'ready');
                        while (!existsSync(${JSON.stringify(locked)})) await new Promise(resolve => setTimeout(resolve, 20));
                    }
                    await callback(draft);
                    appendFileSync(${JSON.stringify(trace)}, JSON.stringify({system:draft.system,messages:draft.messages})+'\\n');
                });
            }});
            return mc.setup(new Proxy(context, { get(target,key) { return key === 'session' ? session : Reflect.get(target,key); } }));
        }};
    `);
    const host = await spawnOpencode2({ existingIsolation: fixture, includeMagicContext: false, probePlugin: probe, visionModel: image !== undefined, magicContextConfig: {
        dreamer: { disable: true }, memory: { enabled: false }, historian: { disable: true }, temporal_awareness: false,
    } });
    let locker: Database | undefined;
    try {
        const client = OpenCode.make({ baseUrl: host.url, headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` } });
        const session = await client.session.create({ location: { directory: host.cwd }, model: { providerID: "openai", id: "mock-model" } });
        await waitForPluginActive(client, host.cwd);
        await client.session.prompt({
            sessionID: session.id,
            text: "LKG-FIRST-TURN",
            ...(image ? { files: [{ uri: `data:image/png;base64,${image}`, name: "pixel.png" }] } : {}),
        });
        await waitForStoragePhase(host, "baseline request for LKG", () =>
            host.mock.requests().find(request => request.rawBody?.includes("LKG-FIRST-TURN")));
        await storageWatchdog(host, "LKG baseline session to become idle", (signal) =>
            client.session.wait({ sessionID: session.id }, { signal }));
        const prompt = client.session.prompt(
            { sessionID: session.id, text: "LKG-BUSY-TURN" },
        );
        // The fixture may fail before it reaches the await for this in-flight turn.
        void prompt.catch(() => {});
        await waitForStoragePhase(host, "second context hook to reach the LKG gate", () => existsSync(ready) || undefined);
        const dbPath = join(fixture.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db");
        // Do not release the write lock until the replay verdict arrives. The host has
        // reached the context hook, so no session-created writer can consume the fault.
        expect(existsSync(dbPath)).toBe(true);
        locker = openTestDb(dbPath, { create: false });
        locker.run("BEGIN IMMEDIATE");
        const databases = inspectOpenFiles(host.pid!, fixture.root, fixture.env).filter(
            (path) => /\.db(?:-wal|-shm)?$/.test(path),
        );
        expect(databases).toContain(dbPath);
        expect(databases.every((path) => path.startsWith(`${fixture.root}/`))).toBe(true);
        console.info(`LKG lsof pid=${host.pid} root=${fixture.root} databases=${JSON.stringify(databases)}`);
        writeFileSync(locked, "locked");
        const log = await waitForStoragePhase(host, "flushed LKG replay decision", () => {
            const content = host.pluginLog();
            return content.includes("lkg_replay_served") ? content : undefined;
        });
        expect(log.slice(-5000)).toContain("lkg_replay_served");
        expect(log).not.toContain("lkg_content_mismatch");
        expect(log).not.toContain("lkg_fit_untrusted");
        await waitForStoragePhase(host, "provider request containing the replayed LKG prefix", () =>
            host.mock.requests().find(request => request.rawBody?.includes("LKG-BUSY-TURN")));
        locker.close();
        locker = undefined;
        await storageWatchdog(host, "host acknowledgement of the LKG prompt", () => prompt);
        await storageWatchdog(host, "replayed LKG session to become idle", (signal) =>
            client.session.wait({ sessionID: session.id }, { signal }));
        const requests = host.mock.requests().filter(request=>request.body.model === "mock-model");
        const busyRequests = requests.filter(request=>JSON.stringify(request.body).includes("LKG-BUSY-TURN"));
        expect(busyRequests).toHaveLength(1);
        if (image) {
            const imageParts = (body: { input?: unknown }) => {
                const message = (Array.isArray(body.input) ? body.input : []).find((item) =>
                    JSON.stringify(item).includes("LKG-FIRST-TURN"),
                ) as { content?: unknown } | undefined;
                return (Array.isArray(message?.content) ? message.content : []).filter((part) =>
                    JSON.stringify(part).includes(image),
                );
            };
            const before = imageParts(requests.find((request) => JSON.stringify(request.body).includes("LKG-FIRST-TURN"))!.body);
            expect(before).toHaveLength(1);
            expect(JSON.stringify(imageParts(busyRequests[0].body))).toBe(JSON.stringify(before));
        }
        const frames = readFileSync(trace,"utf8").trim().split("\n").map(line=>JSON.parse(line));
        expect(frames).toHaveLength(2);
        expect(JSON.stringify(frames[1].messages.slice(0, frames[0].messages.length))).toBe(JSON.stringify(frames[0].messages));
        expect(JSON.stringify(frames[1].system)).toBe(JSON.stringify(frames[0].system));
        console.info("LKG real-host served prefix IDENTICAL; system IDENTICAL; lkg_replay_served");
    } catch (error) {
        console.error(`LKG fixture ${fixture.root}`, readFileSync(logPath,"utf8"), host.stderr());
        throw error;
    } finally {
        locker?.close();
        await host.stop();
    }
}, 360_000);


test("OpenCode 2 background contention releases the server after one busy timeout", async () => {
    const fixture = isolation();
    const version = spawnSync(CLI, ["--version"], {env:fixture.env,cwd:fixture.cwd,encoding:"utf8"});
    expect(version.status).toBe(0);
    console.info(`storage-busy CLI=${CLI} version=${version.stdout.trim()}`);
    const probe = join(fixture.root,"background-probe"); mkdirSync(probe);
    const trigger = join(fixture.root,"trigger");
    const started = join(fixture.root,"started");
    const result = join(fixture.root,"background-result.json");
    const dbPath = join(fixture.env.MAGIC_CONTEXT_STORAGE_DIR!,"context.db");
    writeFileSync(join(probe,"server.js"), `
        import { Database } from ${JSON.stringify(new URL("../../../plugin/src/shared/sqlite.ts", import.meta.url).pathname)};
        import { openTestDb } from ${JSON.stringify(new URL("../../src/test-db.ts", import.meta.url).pathname)};
        import { writeJsonAtomically } from ${JSON.stringify(new URL("../../src/write-json-atomically.ts", import.meta.url).pathname)};
        import { existsSync, writeFileSync } from 'node:fs';
        export default { id:'background-contention-probe', async setup() {
            const db = openTestDb(${JSON.stringify(dbPath)}, undefined, Database);
            db.exec('PRAGMA busy_timeout=5000; CREATE TABLE IF NOT EXISTS scope_background_probe(value INTEGER)');
            const timer = setInterval(() => {
                if (!existsSync(${JSON.stringify(trigger)})) return;
                clearInterval(timer);
                const { timeout } = db.prepare('PRAGMA busy_timeout').get();
                writeFileSync(${JSON.stringify(started)}, 'attempting background transaction');
                let calls = 0;
                let code = null;
                try { db.transaction(() => { calls++; db.exec('INSERT INTO scope_background_probe VALUES (1)'); }).immediate(); }
                catch (error) { code = error.code; }
                finally {
                    db.close();
                    writeJsonAtomically(${JSON.stringify(result)}, { timeout, calls, code });
                }
            }, 20);
        }};
    `);
    const host = await spawnOpencode2({existingIsolation:fixture,probePlugin:probe,magicContextConfig:{dreamer:{disable:true},memory:{enabled:false},historian:{disable:true}}});
    let locker: Bun.Subprocess<"pipe", "pipe", "pipe"> | undefined;
    try {
        const client = OpenCode.make({baseUrl:host.url,headers:{authorization:`Basic ${btoa(`opencode:${host.password}`)}`}});
        const first = await client.session.create({location:{directory:host.cwd},model:{providerID:"openai",id:"mock-model"}});
        const second = await client.session.create({title:"independent session",location:{directory:host.cwd},model:{providerID:"openai",id:"mock-model"}});
        await waitForPluginActive(client,host.cwd);
        expect((await client.session.get({sessionID:second.id})).id).toBe(second.id);
        for (const session of [first, second]) {
            await storageWatchdog(host, "initial session to become idle", (signal) =>
                client.session.wait({sessionID:session.id}, {signal}));
        }
        locker = Bun.spawn(["python3","-u","-c","import sqlite3,sys; db=sqlite3.connect(sys.argv[1]); db.execute('BEGIN IMMEDIATE'); print('locked',flush=True); sys.stdin.buffer.read(); db.rollback()",dbPath],{env:fixture.env,stdin:"pipe",stdout:"pipe",stderr:"pipe"});
        const reader = (locker.stdout as ReadableStream<Uint8Array>).getReader();
        // The writer's acknowledgement is emitted only after BEGIN succeeds.
        try {
            const decoder = new TextDecoder();
            let output = "";
            while (!output.includes("locked\n")) {
                const chunk = await reader.read();
                if (chunk.done) throw new Error("Writer exited before locking");
                output += decoder.decode(chunk.value, {stream:true});
            }
        } finally { reader.releaseLock(); }
        for (const pid of [host.pid,locker.pid]) {
            const fds=spawnSync("lsof",["-p",String(pid),"-Fn"],{encoding:"utf8"});
            expect(fds.status).toBe(0);
            const paths=fds.stdout.split("\n").filter(line=>line.startsWith("n")).map(line=>line.slice(1));
            assertOpenPaths(paths,fixture.root);
            expect(paths.some(path=>path===dbPath)).toBe(true);
            console.info(`background lsof pid=${pid} root=${fixture.root} context_db=${dbPath}`);
        }
        writeFileSync(trigger,"go");
        await waitForStoragePhase(host, "background transaction to attempt writer admission", () => existsSync(started) || undefined);
        // With the external writer still gated, the background attempt must
        // return BUSY and the server must answer an unrelated session request.
        const response = await storageWatchdog(host, "independent session response under contention", (signal) =>
            client.session.get({sessionID:second.id}, {signal}));
        expect(response.id).toBe(second.id);
        const recorded = await waitForStoragePhase(host, "background transaction outcome", () =>
            existsSync(result) ? JSON.parse(readFileSync(result,"utf8")) : undefined);
        expect(locker.exitCode).toBeNull();
        expect(recorded.calls).toBe(0);
        expect(recorded.code).toBe("SQLITE_BUSY");
        expect(recorded.timeout).toBe(5_000);
        locker.stdin.end();
        expect(await locker.exited).toBe(0);
        console.info(`background SQLITE_BUSY; session ${response.id} responded before writer release`);
    } catch (error) {
        console.error(`background fixture ${fixture.root}; original error:`, error);
        console.error(`background host stderr:\n${host.stderr()}`);
        console.error(`background host stdout:\n${host.stdout()}`);
        throw error;
    } finally {
        if (locker) { locker.kill(); await locker.exited; }
        await host.stop();
    }
},360_000);
