import type { DebugMemoryUsageResponse } from "../../plugin/src/shared/rpc-types";
import { MagicContextRpcClient } from "../../plugin/src/shared/rpc-client";
import { OpenCode2TestHarness } from "./opencode2-harness";
import { waitForOpenCode2Observation } from "./opencode2-runner/spawn";
import type { ScenarioHarness } from "./scenario-hosts";

type MessageIndexQueue = DebugMemoryUsageResponse["holders"]["messageIndexQueue"];

/**
 * Observe OpenCode 2's terminal-message index work before a bootstrap turn.
 *
 * The returned barrier waits for a terminal index job from that turn and for
 * all live index work to drain before a test writes directly to context.db.
 * OpenCode's session.wait can finish before the plugin's event subscriber has
 * run the debounced terminal-step index write; context.db existing says nothing
 * about that work. The debug RPC exposes completed terminal jobs, queued timers
 * and active writer locks, so the barrier observes work instead of guessing a
 * safe delay. Reconciliation deferred during the two-minute startup quiet window
 * does not count as active work. Other portable hosts keep their existing completion
 * semantics because this barrier observes the OpenCode 2 terminal-event path.
 */
export async function observeContextDbWrites(
    harness: ScenarioHarness,
): Promise<() => Promise<void>> {
    if (!(harness instanceof OpenCode2TestHarness)) return async () => {};

    const host = harness.opencode;
    const rpc = new MagicContextRpcClient(host.env.MAGIC_CONTEXT_STORAGE_DIR!, host.cwd);
    const readQueue = async (): Promise<MessageIndexQueue> => {
        const debug = await rpc.call<DebugMemoryUsageResponse>("debug.memoryUsage");
        if (debug.pid !== host.pid) {
            throw new Error(`index readiness RPC reached pid ${debug.pid}, expected host pid ${host.pid}`);
        }
        return debug.holders.messageIndexQueue;
    };
    const completedBeforeTurn = (await readQueue()).completedIncrementalKeys;

    return async () => {
        let lastObservation: MessageIndexQueue | undefined;
        try {
            await waitForOpenCode2Observation(
                host,
                "terminal-message index writes to settle before seeding context.db",
                async () => {
                    const queue = await readQueue();
                    lastObservation = queue;
                    const turnCompleted = queue.completedIncrementalKeys > completedBeforeTurn;
                    const noIncrementalWork = queue.queueLength === queue.reconciliationScheduled;
                    const idle = queue.activeSessionLocks === 0 && queue.activeBufferMessages === 0;
                    return turnCompleted && noIncrementalWork && idle ? true : undefined;
                },
                15_000,
            );
        } catch (error) {
            throw new Error(
                `context.db write readiness last observation: ${JSON.stringify(lastObservation)}`,
                { cause: error },
            );
        }
    };
}
