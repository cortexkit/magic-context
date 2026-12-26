import { type FreeTierNotice, registerFreeTierNoticeSink } from "../shared/free-tier-notice";
import { log } from "../shared/logger";
import { isTuiConnected, pushNotification } from "../shared/rpc-notifications";

interface ToastClient {
    tui?: {
        showToast?: (input: {
            body: { title: string; message: string; variant: "warning"; duration: number };
        }) => unknown;
    };
}

/**
 * Show notices about a refused or skipped background model on OpenCode.
 * OpenCode 1 has the SDK's toast.
 * OpenCode 2's server has no toast method, so the notice goes to Magic
 * Context's terminal UI over the RPC socket as a dialog, the same alert the
 * OpenCode 2 terminal uses for its startup conflict notice.
 */
export function bindFreeTierNotice(
    client: ToastClient,
    harness: "opencode" | "opencode2" = "opencode",
): () => void {
    return registerFreeTierNoticeSink(harness, (notice: FreeTierNotice) => {
        if (harness === "opencode" && client.tui?.showToast) {
            const body = { ...notice, variant: "warning" as const, duration: 15_000 };
            try {
                void Promise.resolve(client.tui.showToast({ body })).catch((error: unknown) =>
                    log("[magic-context] free-tier toast could not be shown", error),
                );
            } catch (error) {
                log("[magic-context] free-tier toast could not be shown", error);
                return false;
            }
            return true;
        }
        // Only a terminal attached right now may get the dialog. A queued dialog
        // would replay on every reconnect, and Desktop or a headless server has no
        // terminal at all; the log line stands in for the notice there.
        if (!isTuiConnected()) return false;
        pushNotification(
            "action",
            { action: "show-result-dialog", title: notice.title, message: notice.message },
            undefined,
            { liveOnly: true },
        );
        return true;
    });
}
