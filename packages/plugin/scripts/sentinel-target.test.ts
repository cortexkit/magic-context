import { describe, expect, test } from "bun:test";

describe("sentinel wake target", () => {
    for (const script of ["cache-bust-sentinel", "subagent-failure-sentinel", "transform-latency-sentinel"]) {
        test(`${script} refuses to send without a target before reading input`, async () => {
            const env = { ...process.env };
            delete env.MAGIC_CONTEXT_WAKE_AGENT_ID;
            const child = Bun.spawn([process.execPath, `${import.meta.dir}/${script}.ts`, "--once", "--send", "--db", "/does-not-exist"], {
                env, stdout: "pipe", stderr: "pipe",
            });
            const [stdout, stderr, status] = await Promise.all([
                new Response(child.stdout).text(), new Response(child.stderr).text(), child.exited,
            ]);
            expect(status).toBe(2);
            expect(stdout).toBe("");
            expect(stderr).toBe("--send requires --wake-agent-id <id> or MAGIC_CONTEXT_WAKE_AGENT_ID.\n");
        });
    }

    test("option overrides environment and a missing target is allowed without send", async () => {
        const { resolveWakeAgentId } = await import("./cache-bust-sentinel");
        const previous = process.env.MAGIC_CONTEXT_WAKE_AGENT_ID;
        try {
            delete process.env.MAGIC_CONTEXT_WAKE_AGENT_ID;
            expect(resolveWakeAgentId(false)).toBe("");
            process.env.MAGIC_CONTEXT_WAKE_AGENT_ID = "agent_0000000000000001";
            expect(resolveWakeAgentId(true)).toBe("agent_0000000000000001");
            expect(resolveWakeAgentId(true, "agent_0123456789abcdef")).toBe("agent_0123456789abcdef");
        } finally {
            if (previous === undefined) delete process.env.MAGIC_CONTEXT_WAKE_AGENT_ID;
            else process.env.MAGIC_CONTEXT_WAKE_AGENT_ID = previous;
        }
    });
});
