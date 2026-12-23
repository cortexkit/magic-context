import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { join } from "node:path";
import { createSandbox, NAME, read, type Sandbox, setEnv, waitFor } from "./__tests__/sandbox";
import { runHostCommand } from "./host-command";

// The stand-in program is a shell script.
describe.skipIf(process.platform === "win32")("the host's own command", () => {
    let sandbox: Sandbox;
    let restoreEnv: () => void;
    const never = new AbortController().signal;

    beforeEach(() => {
        sandbox = createSandbox();
        restoreEnv = setEnv(sandbox.env);
    });

    afterEach(() => {
        restoreEnv();
        sandbox.cleanup();
    });

    test("is started once with exactly these arguments", async () => {
        expect(await runHostCommand("1.2.3", { signal: never })).toEqual({ kind: "succeeded" });
        expect(sandbox.commandRuns()).toEqual([["plugin", `${NAME}@1.2.3`, "--global", "--force"]]);
    });

    test("reports a failure with its exit code", async () => {
        process.env.MC_STANDIN_MODE = "fail";
        expect(await runHostCommand("1.2.3", { signal: never })).toEqual({
            kind: "failed",
            reason: "ended with 1",
        });
    });

    test("reports a program that is not on the search path as not started", async () => {
        process.env.PATH = join(sandbox.home, "nothing");
        expect((await runHostCommand("1.2.3", { signal: never })).kind).toBe("not-started");
    });

    test("is not started after a cancel", async () => {
        expect(await runHostCommand("1.2.3", { signal: AbortSignal.abort() })).toEqual({
            kind: "failed",
            reason: "cancelled",
        });
        expect(sandbox.commandRuns()).toEqual([]);
    });

    test("is ended after the time limit", async () => {
        process.env.MC_STANDIN_MODE = "hang";
        const end = await runHostCommand("1.2.3", { signal: never, timeoutMs: 300 });
        expect(end).toEqual({ kind: "failed", reason: "did not end within 0.3 seconds" });
    }, 20_000);

    test("a cancel also ends the processes that the command started", async () => {
        const file = sandbox.settings(join(sandbox.globalDir, "opencode.json"), [NAME]);
        const before = read(file);
        process.env.MC_STANDIN_MODE = "late-grandchild";
        const controller = new AbortController();
        const end = runHostCommand("1.2.3", { signal: controller.signal });
        // The second run is the process started by the first; it changes the settings one second later.
        await waitFor(() => sandbox.commandRuns().length === 2);
        controller.abort();
        expect(await end).toEqual({ kind: "failed", reason: "cancelled" });
        await Bun.sleep(1500); // timing-ok: a survivor writes after 1 s; a slow runner cannot make this fail
        expect(read(file)).toBe(before);
    }, 20_000);

    test("a command that ignores the request to end is killed", async () => {
        const file = sandbox.settings(join(sandbox.globalDir, "opencode.json"), [NAME]);
        process.env.MC_STANDIN_MODE = "ignore-term";
        const controller = new AbortController();
        const end = runHostCommand("1.2.3", { signal: controller.signal });
        await waitFor(() => read(file).includes("1.2.3"));
        controller.abort();
        expect(await end).toEqual({ kind: "failed", reason: "cancelled" });
    }, 30_000);
});
