/**
 * Starts the whole OpenCode 1 plugin the way OpenCode does, in a process of its
 * own. Prints every toast as one JSON line. A line on the standard input closes
 * the project; the end of the input ends the process.
 */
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
    await hooks.event?.({
        event: { type: "server.instance.disposed", properties: { directory } },
    } as Parameters<NonNullable<typeof hooks.event>>[0]);
    print({ title: "disposed" });
}
process.exit(0);
