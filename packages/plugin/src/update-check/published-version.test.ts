import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import {
    createSandbox,
    type Sandbox,
    setEnv,
    startRegistry,
    type TestRegistry,
    waitFor,
} from "./__tests__/sandbox";
import { fetchPublishedVersion, releaseChannel } from "./published-version";

let sandbox: Sandbox;
let restoreEnv: () => void;
let registry: TestRegistry | undefined;

beforeEach(() => {
    sandbox = createSandbox();
    restoreEnv = setEnv(sandbox.env);
});

afterEach(() => {
    registry?.stop();
    registry = undefined;
    restoreEnv();
    sandbox.cleanup();
});

function useRegistry(answer: Parameters<typeof startRegistry>[0]): TestRegistry {
    registry = startRegistry(answer);
    process.env.npm_config_registry = registry.url;
    return registry;
}

describe("the channel of a version", () => {
    test.each([
        ["1.0.0", "latest"],
        ["0.16.0-alpha.1", "alpha"],
        ["0.16.0-beta.1", "beta"],
        ["0.16.0-beta1", "beta"],
        ["0.16.0-rc.1", "rc"],
        ["0.16.0-canary.20260101", "canary"],
        ["0.16.0-next.3+build", "next"],
        ["1.0.0-dev", "latest"],
        ["1.0.0-dev.beta", "latest"],
        ["1.0.0+build-beta", "latest"],
        ["", "latest"],
    ])("%p comes from %s", (version, channel) => {
        expect(releaseChannel(version)).toBe(channel);
    });
});

describe("asking the registry", () => {
    test("asks once, at the address of our package, for JSON", async () => {
        const { requests, url } = useRegistry({ latest: "1.0.0", beta: "1.1.0-beta.1" });
        process.env.npm_config_registry = `${url}///`;
        expect(await fetchPublishedVersion("beta")).toBe("1.1.0-beta.1");
        expect(requests).toEqual([
            { path: "/%40cortexkit/opencode-magic-context", accept: "application/json" },
        ]);
    });

    test("uses the registry of the user's .npmrc, with a part for our scope first", async () => {
        const { url } = useRegistry({ latest: "1.0.0" });
        delete process.env.npm_config_registry;
        writeFileSync(
            join(sandbox.home, ".npmrc"),
            `registry=http://127.0.0.1:1\n@cortexkit:registry=${url}\n`,
        );
        // A project must not choose the registry.
        writeFileSync(join(sandbox.project, ".npmrc"), "registry=http://127.0.0.1:1\n");
        expect(await fetchPublishedVersion("latest")).toBe("1.0.0");
    });

    test("a missing channel gives the version of latest", async () => {
        useRegistry({ latest: "1.0.0" });
        expect(await fetchPublishedVersion("beta")).toBe("1.0.0");
    });

    test.each([
        ["neither the channel nor latest", { next: "1.0.0" }],
        ["a tag that is not text", { latest: "1.0.0", beta: 1 }],
        ["a version that is a word", { latest: "banana" }],
        ["a version with a v", { latest: "v1.0.0" }],
        ["another package in place of a version", { latest: "npm:other@1.0.0" }],
        ["a file address in place of a version", { latest: "file:/x" }],
    ])("%s gives null", async (_, tags) => {
        useRegistry(tags);
        expect(await fetchPublishedVersion("latest")).toBeNull();
    });

    test.each([
        [
            "a status that is not a success",
            () => Response.json({ "dist-tags": { latest: "1.0.0" } }, { status: 500 }),
        ],
        ["an answer that is not JSON", () => new Response("<html>")],
        ["no dist-tags", () => Response.json({})],
        ["a list", () => Response.json([1])],
        ["null", () => Response.json(null)],
    ])("%s gives null, after one request", async (_, answer) => {
        const { requests } = useRegistry(answer);
        expect(await fetchPublishedVersion("latest")).toBeNull();
        expect(requests).toHaveLength(1);
    });

    test("no network gives null", async () => {
        const { url, stop } = useRegistry({});
        stop();
        process.env.npm_config_registry = url;
        expect(await fetchPublishedVersion("latest")).toBeNull();
    });

    test("the time limit ends a request without an answer", async () => {
        useRegistry(() => new Promise<Response>(() => {}) as unknown as Response);
        const start = Date.now();
        expect(await fetchPublishedVersion("latest", { timeoutMs: 100 })).toBeNull();
        expect(Date.now() - start).toBeLessThan(3000);
    });

    const endlessBody = () =>
        new Response(
            new ReadableStream({
                start: (controller) =>
                    controller.enqueue(new TextEncoder().encode('{"dist-tags":')),
            }),
        );

    test("the time limit also ends an answer whose body never finishes", async () => {
        useRegistry(endlessBody);
        const start = Date.now();
        expect(await fetchPublishedVersion("latest", { timeoutMs: 200 })).toBeNull();
        expect(Date.now() - start).toBeLessThan(3000);
    });

    test("a cancel ends a running request", async () => {
        const { requests } = useRegistry(endlessBody);
        const controller = new AbortController();
        const answer = fetchPublishedVersion("latest", { signal: controller.signal });
        await waitFor(() => requests.length === 1);
        const start = Date.now();
        controller.abort();
        expect(await answer).toBeNull();
        expect(Date.now() - start).toBeLessThan(3000);
    });

    test("nothing is asked after a cancel", async () => {
        const { requests } = useRegistry({ latest: "1.0.0" });
        expect(await fetchPublishedVersion("latest", { signal: AbortSignal.abort() })).toBeNull();
        expect(requests).toEqual([]);
    });
});
