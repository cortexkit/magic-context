import { afterEach, beforeEach, describe, expect, jest, spyOn, test } from "bun:test";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import * as rpcNotifications from "../../shared/rpc-notifications";
import {
    __resetNotificationStateForTests,
    drainNotifications,
    isTuiConnected,
    type NotificationSink,
    pushNotification,
} from "../../shared/rpc-notifications";
import { MagicContextRpcServer } from "../../shared/rpc-server";
import { rpcPortFilePath } from "../../shared/rpc-utils";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import * as contextDb from "./context-db";
import { closeRpc, initRpcClient } from "./context-db";
import {
    _resetNotificationSocketStateForTesting,
    type SocketNotification,
    startNotificationSocket,
} from "./notification-socket";

const originalXdgDataHome = process.env.XDG_DATA_HOME;
const tempDirs: string[] = [];
const servers: MagicContextRpcServer[] = [];
const legacyServers: Array<ReturnType<typeof Bun.serve>> = [];
const restoreObservers: Array<() => void> = [];

beforeEach(() => {
    // Let real loopback I/O run, but drive watcher and reconnect delays by hand.
    jest.useFakeTimers({ doNotFake: ["setImmediate", "nextTick", "queueMicrotask"] });
});

afterEach(() => {
    _resetNotificationSocketStateForTesting();
    closeRpc();
    for (const server of servers.splice(0)) {
        server.stop();
    }
    for (const server of legacyServers.splice(0)) server.stop(true);
    for (const restore of restoreObservers.splice(0)) restore();
    jest.useRealTimers();
    __resetNotificationStateForTests();
    for (const dir of tempDirs.splice(0)) {
        rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
    }
    if (originalXdgDataHome === undefined) {
        delete process.env.XDG_DATA_HOME;
    } else {
        process.env.XDG_DATA_HOME = originalXdgDataHome;
    }
});

function makeDataHome(): string {
    const dir = createTestTempDirFromPath(join(tmpdir(), "mc-notification-socket-"));
    tempDirs.push(dir);
    process.env.XDG_DATA_HOME = dir;
    return dir;
}

function storageDir(dataHome: string): string {
    return join(dataHome, "cortexkit", "magic-context");
}

async function startServer(dataHome: string, directory: string): Promise<MagicContextRpcServer> {
    const server = new MagicContextRpcServer(storageDir(dataHome), directory);
    await server.start();
    servers.push(server);
    return server;
}

function eventLog<T>() {
    const values: T[] = [];
    let update = Promise.withResolvers<void>();
    return {
        values,
        emit(value: T) {
            values.push(value);
            const previous = update;
            update = Promise.withResolvers<void>();
            previous.resolve();
        },
        async at(index: number): Promise<T> {
            // Only a new event wakes the waiter; already-recorded events can be read immediately.
            while (values.length <= index) await update.promise;
            return values[index]!;
        },
    };
}

function observeServer() {
    const subscribed = eventLog<NotificationSink>();
    const disconnected = eventLog<NotificationSink>();
    const acknowledged = eventLog<readonly number[]>();
    const { registerNotificationSink, acknowledgeNotifications } = rpcNotifications;
    const register = spyOn(rpcNotifications, "registerNotificationSink").mockImplementation(
        (sink) => {
            const unregister = registerNotificationSink(sink);
            subscribed.emit(sink);
            let live = true;
            return () => {
                unregister();
                if (live) disconnected.emit(sink);
                live = false;
            };
        },
    );
    const acknowledge = spyOn(rpcNotifications, "acknowledgeNotifications").mockImplementation(
        (ids) => {
            acknowledgeNotifications(ids);
            acknowledged.emit(ids);
        },
    );
    restoreObservers.push(() => {
        acknowledge.mockRestore();
        register.mockRestore();
    });
    return { subscribed, disconnected, acknowledged };
}

function observeClient() {
    const sockets = new Set<WebSocket>();
    const hellos = eventLog<{ sessionId?: string; lastReceivedId: number }>();
    const received = eventLog<SocketNotification>();
    const closed = eventLog<WebSocket>();
    const { send } = WebSocket.prototype;
    const observer = spyOn(WebSocket.prototype, "send").mockImplementation(function (
        this: WebSocket,
        data,
    ) {
        if (!sockets.has(this)) {
            sockets.add(this);
            // The first client send is hello, after its protocol listeners have
            // been installed. Our listeners see frames and closes after the client.
            this.addEventListener("message", (event) => {
                const frame = JSON.parse(String(event.data));
                if (frame.type === "notification") received.emit(frame.notification);
            });
            this.addEventListener("close", () => closed.emit(this));
        }
        const frame = JSON.parse(String(data));
        if (frame.type === "hello") {
            hellos.emit({ sessionId: frame.sessionId, lastReceivedId: frame.lastReceivedId });
        }
        send.call(this, data);
    });
    restoreObservers.push(() => observer.mockRestore());
    return { sockets, hellos, received, closed };
}

function startLegacyServer(
    dataHome: string,
    directory: string,
    notifications: SocketNotification[],
) {
    const token = "v032-query-token";
    const sockets = new Set<{ close(): void }>();
    const helloCursors = eventLog<number>();
    const ackCursors = eventLog<number>();
    const closed = eventLog<unknown>();
    const server = Bun.serve({
        hostname: "127.0.0.1",
        port: 0,
        fetch(req, bunServer) {
            const url = new URL(req.url);
            if (url.pathname === "/health") {
                // Frozen v0.32 response: pid only, with no instance_id.
                return Response.json({ ok: true, pid: process.pid });
            }
            if (
                url.pathname === "/ws" &&
                req.headers.get("authorization") === `Bearer ${token}` &&
                bunServer.upgrade(req, { data: {} })
            ) {
                return undefined;
            }
            return new Response("Not Found", { status: 404 });
        },
        websocket: {
            open(ws) {
                sockets.add(ws);
            },
            message(ws, raw) {
                const msg = JSON.parse(String(raw)) as {
                    type?: string;
                    lastReceivedId?: number;
                    cursor?: number;
                };
                if (msg.type === "hello") {
                    const cursor = Number(msg.lastReceivedId ?? 0);
                    helloCursors.emit(cursor);
                    for (const notification of notifications) {
                        if (notification.id > cursor) {
                            ws.send(JSON.stringify({ type: "notification", notification }));
                        }
                    }
                    // Frozen v0.32 acknowledgement: protocol epoch fields did not exist.
                    ws.send(JSON.stringify({ type: "hello-ack" }));
                } else if (msg.type === "ack" && typeof msg.cursor === "number") {
                    ackCursors.emit(msg.cursor);
                }
            },
            close(ws) {
                sockets.delete(ws);
                closed.emit(ws);
            },
        },
    });
    legacyServers.push(server);

    const portFile = rpcPortFilePath(storageDir(dataHome), directory, process.pid);
    mkdirSync(dirname(portFile), { recursive: true });
    writeFileSync(
        portFile,
        JSON.stringify({ port: server.port, pid: process.pid, started_at: Date.now(), token }),
    );
    return { sockets, helloCursors, ackCursors, closed };
}

describe("notification socket", () => {
    test("a home-screen socket receives globals but leaves scoped notifications pending", async () => {
        drainNotifications(Number.MAX_SAFE_INTEGER);
        const dataHome = makeDataHome();
        const directory = "/repo-home-screen";
        const server = observeServer();
        const client = observeClient();
        await startServer(dataHome, directory);
        initRpcClient(directory);

        const received: SocketNotification[] = [];
        startNotificationSocket({
            getSessionId: () => null,
            onNotification: (notification) => {
                received.push(notification);
                return true;
            },
        });
        await server.subscribed.at(0);
        expect(isTuiConnected()).toBe(true);
        expect(isTuiConnected("ses_hidden")).toBe(false);

        pushNotification("scoped", { action: "show-status-dialog" }, "ses_hidden");
        pushNotification("global", { action: "show-status-dialog" });
        await server.acknowledged.at(0);
        expect(client.received.values.map(({ type }) => type)).toEqual(["global"]);
        expect(received.map(({ type }) => type)).toEqual(["global"]);
        expect(drainNotifications(0, "ses_hidden", { sessionOnly: true })).toHaveLength(1);
    }, 30_000);

    test("subscribes to the server of the shown session's directory, not the startup one", async () => {
        // A TUI started in the home directory showing a session from a project
        // directory: the project's server runs that session's commands, so its
        // "show status dialog" push only reaches a socket subscribed to it.
        const dataHome = makeDataHome();
        const home = startLegacyServer(dataHome, "/home-startup", []);
        const project = startLegacyServer(dataHome, "/home-startup/Pictures/project", [
            {
                id: 1,
                type: "action",
                payload: { action: "show-status-dialog" },
                sessionId: "ses_p",
            },
        ]);
        initRpcClient("/home-startup");
        const received: SocketNotification[] = [];
        startNotificationSocket({
            getSessionId: () => "ses_p",
            getSessionDirectory: () => "/home-startup/Pictures/project",
            onNotification: (notification) => {
                received.push(notification);
                return true;
            },
        });
        const subscribedTo = await Promise.race([
            project.helloCursors.at(0).then(() => "project"),
            home.helloCursors.at(0).then(() => "home"),
        ]);
        expect(subscribedTo).toBe("project");
        expect(await project.ackCursors.at(0)).toBe(1);
        expect(received.map(({ type }) => type)).toEqual(["action"]);
        expect(project.sockets.size).toBe(1);
        expect(home.sockets.size).toBe(0);
    }, 30_000);

    test("moves the socket when the shown session changes directory", async () => {
        const dataHome = makeDataHome();
        const home = startLegacyServer(dataHome, "/home-move", []);
        const project = startLegacyServer(dataHome, "/home-move/project", []);
        initRpcClient("/home-move");
        let sessionDirectory: string | null = null;
        startNotificationSocket({
            getSessionId: () => (sessionDirectory ? "ses_moved" : null),
            getSessionDirectory: () => sessionDirectory,
            onNotification: () => true,
        });
        await home.helloCursors.at(0);
        sessionDirectory = "/home-move/project";
        jest.advanceTimersByTime(1_000);
        const subscribedTo = await Promise.race([
            project.helloCursors.at(0).then(() => "project"),
            home.helloCursors.at(1).then(() => "home"),
        ]);
        expect(subscribedTo).toBe("project");
        await home.closed.at(0);
        expect(home.sockets.size).toBe(0);
        expect(project.sockets.size).toBe(1);
    }, 30_000);

    test("overlapping starts create one socket and one delivery", async () => {
        drainNotifications(Number.MAX_SAFE_INTEGER);
        const dataHome = makeDataHome();
        const directory = "/repo-overlapping-start";
        const server = observeServer();
        const client = observeClient();
        const resolveTarget = spyOn(contextDb, "resolveNotificationTarget");
        restoreObservers.push(() => resolveTarget.mockRestore());
        await startServer(dataHome, directory);
        initRpcClient(directory);

        const deliveries: string[] = [];
        const options = {
            getSessionId: () => "ses_once",
            onNotification: (notification: SocketNotification) => {
                deliveries.push(notification.type);
                return true;
            },
        };
        startNotificationSocket(options);
        startNotificationSocket(options);
        expect(resolveTarget).toHaveBeenCalledTimes(1);
        await server.subscribed.at(0);
        expect(isTuiConnected("ses_once")).toBe(true);
        pushNotification("once", { ok: true }, "ses_once");
        // The second push is an in-order barrier for the first push's frames
        // and handlers. Acknowledging it drains both without a quiet period.
        pushNotification("barrier", {}, "ses_once");
        const barrier = await client.received.at(1);
        expect(barrier.type).toBe("barrier");
        expect(await server.acknowledged.at(1)).toEqual([barrier.id]);
        expect(server.subscribed.values).toHaveLength(1);
        expect(client.sockets.size).toBe(1);
        expect(deliveries).toEqual(["once", "barrier"]);
    }, 30_000);

    test("uses the active session cursor when switching sessions", async () => {
        drainNotifications(Number.MAX_SAFE_INTEGER);
        const dataHome = makeDataHome();
        const directory = "/repo-session-cursors";
        const server = observeServer();
        const client = observeClient();
        await startServer(dataHome, directory);
        initRpcClient(directory);

        let activeSession = "ses_A";
        const received: SocketNotification[] = [];
        startNotificationSocket({
            getSessionId: () => activeSession,
            onNotification: (notification) => {
                received.push(notification);
                return true;
            },
        });

        expect((await server.subscribed.at(0)).sessionId).toBe("ses_A");
        pushNotification("for-b", { action: "show-status-dialog" }, "ses_B");
        pushNotification("for-a", { action: "show-status-dialog" }, "ses_A");
        await server.acknowledged.at(0);
        expect(received.map(({ type }) => type)).toEqual(["for-a"]);

        activeSession = "ses_B";
        jest.advanceTimersByTime(1_000);
        expect(await client.hellos.at(1)).toMatchObject({ sessionId: "ses_B", lastReceivedId: 0 });
        expect((await server.subscribed.at(1)).sessionId).toBe("ses_B");
        await server.acknowledged.at(1);
        expect(received.map(({ type }) => type)).toEqual(["for-a", "for-b"]);
    }, 30_000);

    test("clears cursors and deduplication when a fresh server reuses notification ids", async () => {
        __resetNotificationStateForTests();
        const dataHome = makeDataHome();
        const directory = "/repo-reconnect";
        const server = observeServer();
        const client = observeClient();
        const first = await startServer(dataHome, directory);
        initRpcClient(directory);

        const received: SocketNotification[] = [];
        startNotificationSocket({
            getSessionId: () => "ses_R",
            onNotification: (notification) => {
                received.push(notification);
                return true;
            },
        });
        await server.subscribed.at(0);

        pushNotification("before-restart", { action: "show-status-dialog" }, "ses_R");
        expect(await server.acknowledged.at(0)).toEqual([1]);
        expect(drainNotifications(0, "ses_R")).toEqual([]);
        expect(received.map(({ id }) => id)).toEqual([1]);

        first.stop();
        await client.closed.at(0);
        expect(isTuiConnected("ses_R")).toBe(false);
        // A process restart recreates module state as well as the RPC server. The
        // client state intentionally survives so reused ids exercise epoch reset.
        __resetNotificationStateForTests();
        pushNotification("queued-after-restart", { action: "show-status-dialog" }, "ses_R");
        // A fresh id after the reused one proves the replacement backlog has
        // drained even if a stale deduplication entry suppressed the reused id.
        pushNotification("end-of-backlog", {}, "ses_R");
        await startServer(dataHome, directory);
        jest.advanceTimersByTime(500);
        expect(await server.acknowledged.at(2)).toEqual([2]);
        expect(received.map(({ type, id }) => [type, id])).toEqual([
            ["before-restart", 1],
            ["queued-after-restart", 1],
            ["end-of-backlog", 2],
        ]);
    }, 30_000);

    test("acknowledges only consumed ids and redelivers a failed earlier notification", async () => {
        __resetNotificationStateForTests();
        const dataHome = makeDataHome();
        const directory = "/repo-exact-ack";
        const server = observeServer();
        const client = observeClient();
        await startServer(dataHome, directory);
        initRpcClient(directory);

        const firstResult = Promise.withResolvers<boolean>();
        let slowCalls = 0;
        let fastCalls = 0;
        startNotificationSocket({
            getSessionId: () => "ses_exact",
            onNotification: (notification) => {
                if (notification.type === "slow") {
                    slowCalls += 1;
                    return slowCalls === 1 ? firstResult.promise : true;
                }
                fastCalls += 1;
                return true;
            },
        });
        await server.subscribed.at(0);

        pushNotification("slow", { action: "show-status-dialog" }, "ses_exact");
        pushNotification("fast", { action: "show-toast" }, "ses_exact");
        const fast = await client.received.at(1);
        expect(fast.type).toBe("fast");
        expect(slowCalls).toBe(1);
        expect(fastCalls).toBe(0);
        firstResult.resolve(false);
        expect(await server.acknowledged.at(0)).toEqual([fast.id]);
        expect(fastCalls).toBe(1);
        const pending = drainNotifications(0, "ses_exact");
        expect(pending.map(({ type }) => type)).toEqual(["slow"]);

        _resetNotificationSocketStateForTesting();
        await server.disconnected.at(0);
        expect(isTuiConnected("ses_exact")).toBe(false);
        startNotificationSocket({
            getSessionId: () => "ses_exact",
            onNotification: (notification) => {
                if (notification.type === "slow") slowCalls += 1;
                if (notification.type === "fast") fastCalls += 1;
                return true;
            },
        });
        expect(await server.acknowledged.at(1)).toEqual([pending[0]!.id]);
        expect(slowCalls).toBe(2);
        expect(fastCalls).toBe(1);
    }, 30_000);

    test("legacy mode keeps its watermark behind a declined notification across reconnect", async () => {
        const dataHome = makeDataHome();
        const directory = "/repo-v032-notifications";
        const sessionId = "ses_v032";
        const client = observeClient();
        const legacy = startLegacyServer(dataHome, directory, [
            { id: 1, type: "declined", payload: {}, sessionId },
            { id: 2, type: "consumed", payload: {}, sessionId },
        ]);
        initRpcClient(directory);

        let declinedCalls = 0;
        let consumedCalls = 0;
        startNotificationSocket({
            getSessionId: () => sessionId,
            onNotification: (notification) => {
                if (notification.type === "declined") {
                    declinedCalls += 1;
                    return declinedCalls > 1;
                }
                consumedCalls += 1;
                return true;
            },
        });

        expect(await legacy.ackCursors.at(0)).toBe(0);
        expect(declinedCalls).toBe(1);
        expect(consumedCalls).toBe(1);
        for (const ws of legacy.sockets) ws.close();

        await client.closed.at(0);
        jest.advanceTimersByTime(500);
        expect(await legacy.helloCursors.at(1)).toBe(0);
        // The redelivered first notification and the deduplicated second each
        // acknowledge the same cursor, now safe because both were consumed.
        expect(await legacy.ackCursors.at(1)).toBe(2);
        expect(await legacy.ackCursors.at(2)).toBe(2);
        expect(declinedCalls).toBe(2);
        expect(consumedCalls).toBe(1);
    }, 30_000);

    test("serializes back-to-back dialog notification handlers", async () => {
        __resetNotificationStateForTests();
        const dataHome = makeDataHome();
        const directory = "/repo-serialized-dialogs";
        const server = observeServer();
        const client = observeClient();
        await startServer(dataHome, directory);
        initRpcClient(directory);

        const firstSettled = Promise.withResolvers<void>();
        const events: string[] = [];
        startNotificationSocket({
            getSessionId: () => "ses_dialogs",
            onNotification: async (notification) => {
                events.push(`start:${notification.type}`);
                if (notification.type === "dialog-one") await firstSettled.promise;
                events.push(`finish:${notification.type}`);
                return true;
            },
        });
        await server.subscribed.at(0);

        pushNotification("dialog-one", { action: "show-status-dialog" }, "ses_dialogs");
        pushNotification("dialog-two", { action: "show-upgrade-dialog" }, "ses_dialogs");
        // The client has received the second frame while the first handler is
        // still gated. It may queue it but must not start its dialog yet.
        const second = await client.received.at(1);
        expect(second.type).toBe("dialog-two");
        expect(events).toEqual(["start:dialog-one"]);

        firstSettled.resolve();
        expect(await server.acknowledged.at(1)).toEqual([second.id]);
        expect(events).toEqual([
            "start:dialog-one",
            "finish:dialog-one",
            "start:dialog-two",
            "finish:dialog-two",
        ]);
    }, 30_000);
});
