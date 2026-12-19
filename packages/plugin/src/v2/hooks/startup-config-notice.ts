import type { MagicContextPluginConfig } from "../../config";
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
}

/**
 * Report the loaded config's warnings when OpenCode 2 starts a project.
 *
 * Ordinary config warnings go to the log only. A model setting without a
 * provider is also queued as a process-wide toast, the same channel the update
 * notice uses: the Magic Context TUI shows it once it connects. A host with no
 * Magic Context TUI attached (for example `opencode run`) never drains the
 * queue, so there the warning is in the log and in `doctor` only.
 */
export function reportV2StartupConfigWarnings(
    config: MagicContextPluginConfig & { configWarnings?: string[] },
): void {
    for (const warning of new Set(config.configWarnings)) {
        log(`[magic-context] config warning: ${warning}`);
    }
    const malformed = findMalformedModelReferences(config, "opencode");
    if (malformed.length === 0) return;
    const notice = formatMalformedModelReferencesNotice(malformed);
    log(`[magic-context] config warning: ${notice}`);
    if (notifiedModelReferenceNotices.has(notice)) return;
    notifiedModelReferenceNotices.add(notice);
    pushNotification("toast", { message: notice, variant: "warning" });
}
