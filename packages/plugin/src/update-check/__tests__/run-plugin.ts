/**
 * Starts the whole OpenCode 1 plugin the way OpenCode does, in a process of its
 * own. Prints every toast as one JSON line. Input closes the project like
 * OpenCode does; the end of the input ends the process.
 */
import { readdirSync } from "node:fs";
import { tmpdir } from "node:os";
import type { PluginInput } from "@opencode-ai/plugin";
import plugin from "../../index";

const directory = process.argv[2]!;
const print = (value: unknown) => console.log(JSON.stringify(value));

const hooks = await plugin.server({
    directory,
    worktree: directory,
    client: {
        tui: { showToast: async ({ body }: { body: unknown }) => print(body) },
        config: { get: async () => ({ data: {} }) },
        session: { list: async () => ({ data: [] }) },
    },
} as unknown as PluginInput);

for await (const _ of Bun.stdin.stream()) {
    // The hook is the one that comes first in OpenCode, and the event follows.
    if (!hooks.dispose) throw new Error("the plugin offers no dispose hook");
    await hooks.dispose();
    // Looked at right here, because OpenCode can end the process now.
    const left = readdirSync(tmpdir()).some((name) => name.startsWith("mc-update-install-"));
    print({ title: left ? "disposed too early" : "disposed" });
    await hooks.event?.({
        event: { type: "server.instance.disposed", properties: { directory } },
    } as Parameters<NonNullable<typeof hooks.event>>[0]);
    print({ title: "disposed event" });
}
process.exit(0);
