import { afterEach, expect, mock, test } from "bun:test";
import { _resetFreeTierNoticesForTesting, reportFreeTierRefusal } from "../shared/free-tier-notice";
import {
    __resetNotificationStateForTests,
    drainNotifications,
    type RpcNotification,
    registerNotificationSink,
} from "../shared/rpc-notifications";
import { bindStaleBuildNotice } from "./stale-build-notice";

afterEach(() => {
    _resetFreeTierNoticesForTesting();
    __resetNotificationStateForTests();
});

const MESSAGE =
    "opencode/deepseek-v4.1-flash-free refuses Magic Context's background work on its free tier. When it refuses, Magic Context moves on to the next model in your chain, or stops the run if none is left. To avoid this, set a different model for summaries (`historian.opencode.model`) and nightly tasks (`dreamer.opencode.model`) in magic-context.jsonc.";

test("OpenCode 1 shows the notice once as a warning toast", () => {
    const showToast = mock(async () => undefined);
    // The OpenCode 1 entry binds host notices through this call.
    bindStaleBuildNotice({ tui: { showToast } }, "file:///tmp/plugin/src/index.ts");

    reportFreeTierRefusal("opencode/deepseek-v4.1-flash-free", "historian", "opencode");
    reportFreeTierRefusal("opencode/deepseek-v4.1-flash-free", "dreamer", "opencode");

    expect(showToast.mock.calls as unknown[]).toEqual([
        [
            {
                body: {
                    title: "Magic Context: free model refused background work",
                    message: MESSAGE,
                    variant: "warning",
                    duration: 15_000,
                },
            },
        ],
    ]);
    // The toast is the whole delivery: nothing waits in the terminal's replay queue.
    expect(drainNotifications()).toEqual([]);
});

test("OpenCode 2 sends one dialog to an attached terminal and never queues it", () => {
    // The OpenCode 2 server entry binds host notices through this call.
    bindStaleBuildNotice({}, "file:///tmp/plugin/src/v2/server.ts", "opencode2");

    // No terminal attached (Desktop, headless): only the log records the refusal.
    expect(
        reportFreeTierRefusal("opencode/deepseek-v4.1-flash-free", "historian", "opencode2"),
    ).toBe(false);
    expect(drainNotifications()).toEqual([]);

    const sent: RpcNotification[] = [];
    registerNotificationSink({ protocol: 2, sessionId: "ses-a", send: (n) => sent.push(n) });
    expect(
        reportFreeTierRefusal("opencode/deepseek-v4.1-flash-free", "historian", "opencode2"),
    ).toBe(true);
    expect(reportFreeTierRefusal("opencode/deepseek-v4.1-flash-free", "dreamer", "opencode2")).toBe(
        false,
    );

    expect(sent.map(({ type, payload, sessionId }) => ({ type, payload, sessionId }))).toEqual([
        {
            type: "action",
            payload: {
                action: "show-result-dialog",
                title: "Magic Context: free model refused background work",
                message: MESSAGE,
            },
            sessionId: undefined,
        },
    ]);
    // A reconnecting terminal must not get the dialog again.
    expect(drainNotifications()).toEqual([]);
});
