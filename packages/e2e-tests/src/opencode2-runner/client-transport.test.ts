import { expect, test } from "bun:test";
import { once } from "node:events";
import { createServer } from "node:http";
import type { Socket } from "node:net";
import { OpenCode } from "@opencode/client";
import { registerOpenCode2Origin } from "./client-transport";

test("OpenCode 2 prompt POSTs survive a peer that closes reused sockets", async () => {
    const sockets = new Set<Socket>();
    let requests = 0;
    const server = createServer((request, response) => {
        request.on("end", () => {
            requests += 1;
            // Close at reuse to exercise the transport error without racing an idle timer.
            if (sockets.has(request.socket)) {
                request.socket.destroy();
                return;
            }
            sockets.add(request.socket);
            response.setHeader("content-type", "application/json");
            response.end(JSON.stringify({ data: { id: `message-${requests}` } }));
        });
        request.resume();
    });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    const address = server.address();
    if (!address || typeof address === "string") throw new Error("Expected a loopback listener");
    const baseUrl = `http://127.0.0.1:${address.port}`;
    const unregister = registerOpenCode2Origin(baseUrl);
    try {
        const client = OpenCode.make({ baseUrl });
        expect(await client.session.prompt({ sessionID: "test", text: "first" })).toMatchObject({ id: "message-1" });
        expect(await client.session.prompt({ sessionID: "test", text: "second" })).toMatchObject({ id: "message-2" });
        expect(sockets.size).toBe(2);
        expect(requests).toBe(2);
    } finally {
        unregister();
        server.closeAllConnections();
        await new Promise<void>((resolve, reject) => server.close((error) => error ? reject(error) : resolve()));
    }
});
