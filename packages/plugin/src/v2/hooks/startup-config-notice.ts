import type { MagicContextPluginConfig } from "../../config";
import {
    claimConfigWarningsNotice,
    resetConfigWarningsNoticeForTest,
} from "../../shared/config-warning-surface";
import { log } from "../../shared/logger";
import {
    findMalformedModelReferences,
    formatMalformedModelReferencesNotice,
} from "../../shared/model-resolution";
import { pushNotification } from "../../shared/rpc-notifications";

/** Notices already queued by this process, so each project start does not repeat one. */
const notifiedModelReferenceNotices = new Set<string>();

/** Forget the notices queued by this process (tests only). */
export function resetStartupConfigNoticesForTest(): void {
    notifiedModelReferenceNotices.clear();
    resetConfigWarningsNoticeForTest();
}

/**
 * Report the loaded config's warnings when OpenCode 2 starts a project.
 *
 * Every warning goes to the log. Settings that were ignored, removed or
 * invalid, and a model setting without a provider, are also queued as
 * process-wide toasts, the same channel the update notice uses: the Magic
 * Context TUI shows them once it connects. A host with no Magic Context TUI
 * attached (for example `opencode run`) never drains the queue, so there the
 * warnings are in the log and in `doctor` only.
 */
export function reportV2StartupConfigWarnings(
    config: MagicContextPluginConfig & { configWarnings?: string[] },
): void {
    for (const warning of new Set(config.configWarnings)) {
        log(`[magic-context] config warning: ${warning}`);
    }
    const settings = claimConfigWarningsNotice(config.configWarnings);
    // Several lines need longer than the host's default for a toast.
    if (settings)
        pushNotification("toast", { message: settings, variant: "warning", duration: 15_000 });
    const malformed = findMalformedModelReferences(config, "opencode");
    if (malformed.length === 0) return;
    const notice = formatMalformedModelReferencesNotice(malformed);
    log(`[magic-context] config warning: ${notice}`);
    if (notifiedModelReferenceNotices.has(notice)) return;
    notifiedModelReferenceNotices.add(notice);
    pushNotification("toast", { message: notice, variant: "warning" });
}
