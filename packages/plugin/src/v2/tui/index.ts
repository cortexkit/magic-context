import { createElement, spread } from "@opentui/solid";
import { loadPluginConfigDetailed } from "../../config";
import { COMPACTION_ENABLED_PATH } from "../../config/agent-disable";
import type { ConflictResult } from "../../shared/conflict-detector";
import { log } from "../../shared/logger";
import { getOpenCodeConfigDir } from "../../shared/opencode-config-dir";
import {
    detectOpenCode2Conflicts,
    formatOpenCode2ConflictNotice,
} from "../../shared/opencode2-conflicts";
import { ownAppNotice, ownAppStartup } from "../../shared/own-app-record";
import { pluginPackageVersion } from "../../shared/plugin-package-version";
import type { SidebarSnapshot, StatusDetail } from "../../shared/rpc-types";
import {
    buildUnavailableStatusView,
    checkpointInstructionStatusText,
} from "../../shared/status-view";
import { statusVersionNotice } from "../../shared/status-view-check";
import { compactionOffSidebarRows, nativeCompactionContextLabel } from "../../tui/compaction-off";
import {
    closeRpc,
    getCompartmentCount,
    initRpcClient,
    loadSidebarSnapshot,
    loadStatusDetail,
    requestRecomp,
    type StatusDetailResult,
} from "../../tui/data/context-db";
import {
    type SocketNotification,
    startNotificationSocket,
    stopNotificationSocket,
} from "../../tui/data/notification-socket";
import { directoryForSession } from "../../tui/data/session-directory";
import { eventSessionID } from "./events";
import { mountV1Sidebar, sessionDirectory, type V1SidebarMount } from "./sidebar-mount";
import { mountV1StatusDialog, type V1StatusDialogMount } from "./status-dialog-mount";
import type { V2SidebarState, V2TuiContext } from "./types";

const SIDEBAR_REFRESH_MS = 1_000;
const inflight = new Set<string>();
const refreshedAt = new Map<string, number>();

function compactTokens(value: number): string {
    if (value >= 1_000_000) return `${(value / 1_000_000).toFixed(1)}M`;
    if (value >= 1_000) return `${Math.round(value / 1_000)}K`;
    return String(value);
}

/**
 * Plain-text projection of the sidebar snapshot, used only when the real v1
 * component cannot be loaded because the host registers no OpenTUI runtime
 * modules (`opentui:runtime-module:*`). That arm is reachable on a host that
 * boots the TUI without OpenTUI's runtime-plugin support installed — for
 * example a future or cut-down OpenCode 2 TUI, or any embedding of this setup
 * outside the packaged host. GA 2.0.5 and 2.0.11 both register the modules, so
 * on those hosts the v1 component is what paints.
 *
 * Exported for test access; mirrors the v1 sidebar's compaction-off rows.
 */
export function sidebarText(snapshot: SidebarSnapshot | undefined): string {
    if (!snapshot) return "Magic Context · loading…";
    const warnings = [snapshot.lastTransformError, snapshot.projectBindingWarning]
        .filter(Boolean)
        .map((text) => `Warning: ${text}`);
    if (snapshot.compaction_enabled === false) {
        return [
            "Magic Context",
            nativeCompactionContextLabel(snapshot),
            ...compactionOffSidebarRows(snapshot).map((row) => `${row.label} ${row.value}`),
            ...(snapshot.readySmartNoteCount > 0
                ? [`Smart Notes ${snapshot.readySmartNoteCount} ready`]
                : []),
            ...warnings,
        ].join("\n");
    }
    const pressure =
        snapshot.contextLimit > 0
            ? `${snapshot.usagePercentage.toFixed(1)}% · ${compactTokens(snapshot.inputTokens)}/${compactTokens(snapshot.contextLimit)}`
            : `${compactTokens(snapshot.inputTokens)} tokens`;
    const historian = snapshot.historianRunning ? "running" : "idle";
    return [
        "Magic Context",
        `Context ${pressure}`,
        `Historian ${historian} · C:${snapshot.compartmentCount}`,
        `Memories ${snapshot.memoryBlockCount}/${snapshot.memoryCount} · Q:${snapshot.pendingOpsCount}`,
        ...warnings,
    ].join("\n");
}

/**
 * Plain-text projection of the status snapshot, used only when the real v1
 * dialog component cannot be mounted — a host that publishes no component
 * dialog surface, or one that registers no OpenTUI runtime modules
 * (`opentui:runtime-module:*`). GA 2.0.5 and 2.0.11 do both, so on those hosts
 * the v1 dialog is what paints.
 *
 * Exported for test access.
 */
export function statusText(
    detail: Pick<
        StatusDetail,
        | "contextLimit"
        | "usagePercentage"
        | "inputTokens"
        | "compaction_enabled"
        | "historianRunning"
        | "compartmentCount"
        | "memoryBlockCount"
        | "memoryCount"
        | "pendingOpsCount"
        | "configGeneration"
        | "configAdoptedAt"
        | "configReloadFailure"
        | "lastTransformError"
        | "projectBindingWarning"
        | "checkpointInstructions"
    >,
): string {
    const context =
        detail.contextLimit > 0
            ? `${detail.usagePercentage.toFixed(1)}% (${compactTokens(detail.inputTokens)}/${compactTokens(detail.contextLimit)} tokens)`
            : `${compactTokens(detail.inputTokens)} tokens`;
    return [
        ...(detail.compaction_enabled === false
            ? [
                  `Compaction: disabled (${COMPACTION_ENABLED_PATH}: false) — native compaction owns the context window.`,
              ]
            : []),
        `Context: ${context}`,
        `Historian: ${detail.historianRunning ? "running" : "idle"}`,
        `Compartments: ${detail.compartmentCount}`,
        `Memories: ${detail.memoryBlockCount} injected / ${detail.memoryCount} stored`,
        `Pending reductions: ${detail.pendingOpsCount}`,
        ...(detail.checkpointInstructions?.tokens
            ? [`Instructions: ${checkpointInstructionStatusText(detail.checkpointInstructions)}`]
            : []),
        `Harness: opencode2`,
        ...(detail.configGeneration === undefined
            ? []
            : [
                  `Config generation: ${detail.configGeneration} (adopted ${detail.configAdoptedAt ? new Date(detail.configAdoptedAt).toLocaleString() : "unknown"})`,
              ]),
        ...(detail.configReloadFailure
            ? [
                  `Config reload failed ${detail.configReloadFailure.path}: ${detail.configReloadFailure.message}`,
              ]
            : []),
        ...(detail.lastTransformError ? [`Warning: ${detail.lastTransformError}`] : []),
        ...(detail.projectBindingWarning ? [`Warning: ${detail.projectBindingWarning}`] : []),
    ].join("\n");
}

/**
 * Plain-text status for one checked result: the status lines above, or the
 * "status unavailable" view as text when there is no usable snapshot. A
 * server/UI version difference is named first in both cases.
 *
 * Exported for test access.
 */
export function statusTextFor(status: StatusDetailResult): string {
    if (status.state === "unavailable") {
        const view = buildUnavailableStatusView(status.reason, status.versions, {
            version: pluginPackageVersion() ?? "unknown",
        });
        return [
            `${view.headline.left.text}: ${view.headline.right.text}`,
            ...view.sections.flatMap((section) =>
                section.rows.map((row) => `${row.label}: ${row.value}`),
            ),
            ...view.warnings.map((warning) => warning.text),
        ].join("\n");
    }
    const notice = statusVersionNotice(status.versions);
    const text = statusText({
        ...status.source,
        historianRunning: status.extras.historianRunning,
        lastTransformError: status.extras.lastTransformError,
    });
    return [
        ...(notice ? [notice] : []),
        text,
        ...(status.source.dreamerSkipped ?? []).map((reason) => `Dreamer skipped: ${reason}`),
    ].join("\n");
}

function currentSessionID(context: V2TuiContext): string | null {
    const route = context.ui.router.current();
    return route.type === "session" && route.sessionID ? route.sessionID : null;
}

type JsxFactory = (type: string, props: Record<string, unknown>) => unknown;

/**
 * The config read behind the terminal's conflict check, replaceable so a test
 * can make the check itself fail. Read only: the server process owns the
 * runtime settings a full load applies.
 */
export const v2TuiConflictCheck = {
    loadConfig: (directory: string) => loadPluginConfigDetailed(directory, false).config,
};

/**
 * The conflict that turned Magic Context off for this terminal's project, or
 * null when there is none. The server makes the same decision through the same
 * function at its setup and then starts nothing, so this terminal must not wait
 * on a server that never comes. A failed check is logged and treated as no
 * conflict, which leaves the terminal exactly as it is without one.
 */
function startupConflict(directory: string): ConflictResult | null {
    try {
        const config = v2TuiConflictCheck.loadConfig(directory);
        // The server checks for conflicts only when Magic Context is enabled in
        // its config; when it is switched off there is no conflict to report.
        if (!config.enabled) return null;
        const result = detectOpenCode2Conflicts(directory, config);
        return result.hasConflict ? result : null;
    } catch (error) {
        log("[magic-context] v2 TUI conflict check failed; continuing without it", error);
        return null;
    }
}

/**
 * The terminal for a project where Magic Context is off because of a conflict:
 * one alert with the reasons when the terminal starts, and a sidebar that says
 * Magic Context is off and why in place of a panel that would look running.
 * There is no Magic Context server for this project, so nothing here opens its
 * RPC client or notification socket.
 */
function setupConflictNotice(
    context: V2TuiContext,
    jsx: JsxFactory,
    conflict: ConflictResult,
): () => void {
    const notice = formatOpenCode2ConflictNotice(conflict);
    const unregisterSlot = context.ui.slot({
        append: "sidebar.content",
        render: () => jsx("text", { children: notice.sidebar }),
    });
    const dialogFailed = (error: unknown) =>
        log("[magic-context] v2 TUI conflict dialog could not be shown", error);
    try {
        // Not awaited: the alert resolves only when the person closes it, and
        // setup has to return to the host before that.
        void Promise.resolve(
            context.ui.dialog.alert({ title: notice.title, message: notice.message }),
        ).catch(dialogFailed);
    } catch (error) {
        dialogFailed(error);
    }
    log(
        `[magic-context] v2 TUI: Magic Context is off for this project: ${conflict.reasons.join("; ")}`,
    );
    return () => unregisterSlot();
}

export async function setupWithJsx(context: V2TuiContext, jsx: JsxFactory): Promise<() => void> {
    const ownership = ownAppStartup("opencode2", getOpenCodeConfigDir());
    if (ownership.state !== "none") {
        if (!ownership.shown) {
            ownership.shown = true;
            context.ui.toast.show({ message: ownAppNotice[ownership.state], variant: "warning" });
        }
        return () => {};
    }
    const directory = context.location?.directory ?? context.data.location.default().directory;
    const conflict = startupConflict(directory);
    if (conflict) return setupConflictNotice(context, jsx, conflict);
    // The server command registry is the single /ctx-* registration for OpenCode 2.
    // This TUI handles its notifications; a keymap slash layer would duplicate the
    // palette entries and would not be available to clients without a TUI.
    initRpcClient(directory);
    const [sidebar, updateSidebar] = context.storage.memory<V2SidebarState>(
        "magic-context.sidebar.v2",
        { initial: { snapshots: {} } },
    );

    // The TUI can show a session from another directory than the one it
    // started in; session-scoped calls go to that session's own server.
    const directoryOf = (sessionID: string): string =>
        directoryForSession(sessionDirectory(context, sessionID), directory);

    const refresh = async (sessionID: string, force = false): Promise<void> => {
        if (!sessionID || inflight.has(sessionID)) return;
        const now = Date.now();
        if (!force && now - (refreshedAt.get(sessionID) ?? 0) < SIDEBAR_REFRESH_MS) return;
        refreshedAt.set(sessionID, now);
        inflight.add(sessionID);
        try {
            const snapshot = await loadSidebarSnapshot(sessionID, directoryOf(sessionID));
            updateSidebar((draft) => {
                draft.snapshots[sessionID] = snapshot;
            });
            context.renderer.requestRender();
        } finally {
            inflight.delete(sessionID);
        }
    };

    const showStatus = async (target = currentSessionID(context)) => {
        if (!target) {
            context.ui.toast.show({ message: "No active session", variant: "warning" });
            return false;
        }
        const result = await loadStatusDetail(target, directoryOf(target));
        if (currentSessionID(context) !== target) return false;
        // A result without a usable snapshot still opens the dialog, which then
        // names why the status is unavailable.
        const mounted = statusDialog;
        if (mounted) {
            try {
                mounted.show(result);
                return true;
            } catch (error) {
                // A component that throws while opening would leave the host
                // with a dead dialog surface. Degrade to the text dialog for the
                // rest of this TUI session and say so once.
                statusDialog = null;
                log("[magic-context] v2 status dialog failed; using text", error);
            }
        }
        await context.ui.dialog.alert({
            title: "Magic Context status",
            message: statusTextFor(result),
        });
        return true;
    };

    const showRecomp = async (target = currentSessionID(context)) => {
        if (!target) {
            context.ui.toast.show({ message: "No active session", variant: "warning" });
            return false;
        }
        const count = await getCompartmentCount(target, directoryOf(target));
        if (currentSessionID(context) !== target) return false;
        if (!count.ok) {
            context.ui.toast.show({ message: "Unable to load recomp details", variant: "error" });
            return false;
        }
        const confirmed = await context.ui.dialog.confirm({
            title: "Recomp confirmation",
            message: [
                count.count === 0
                    ? "This session has no compartments yet; recomp will build them from raw history."
                    : `This session has ${count.count} compartments.`,
                "Recomp rebuilds compressed history and can consume significant tokens.",
            ].join("\n\n"),
            label: { confirm: "Run recomp", cancel: "Cancel" },
        });
        if (!confirmed) return true;
        const requested = await requestRecomp(target, directoryOf(target));
        context.ui.toast.show({
            message: requested
                ? "Recomp requested; historian will start shortly"
                : "Recomp request failed",
            variant: requested ? "info" : "error",
        });
        if (requested) void refresh(target, true);
        return requested;
    };

    // One sidebar: the OpenCode 1 component, mounted on the v2 slot through the
    // host's own OpenTUI runtime. `mountV1Sidebar` returns null only when the
    // host registers no runtime modules to load it through, which is the single
    // case the plain-text projection covers.
    let mountedSidebar: V1SidebarMount | null = await mountV1Sidebar(context, directory);
    // One status view: the OpenCode 1 dialog component, mounted on the v2 dialog
    // surface through the host's own OpenTUI runtime. `mountV1StatusDialog`
    // returns null only for a host that cannot render a component dialog, which
    // is the single case the plain-text projection covers.
    let statusDialog: V1StatusDialogMount | null = await mountV1StatusDialog(context);
    const unregisterSlot = context.ui.slot({
        append: "sidebar.content",
        render: (input) => {
            const mounted = mountedSidebar;
            if (mounted) {
                try {
                    return mounted.render(input);
                } catch (error) {
                    // A component that throws mid-paint would take the host's
                    // sidebar down with it. Degrade to the text projection for
                    // the rest of this TUI session and say so once.
                    mountedSidebar = null;
                    mounted.dispose();
                    log("[magic-context] v2 sidebar component failed; using text", error);
                }
            }
            void refresh(input.sessionID);
            return jsx("text", { children: sidebarText(sidebar.snapshots[input.sessionID]) });
        },
    });

    // Only the text projection needs the sidebar snapshot store; the mounted
    // component keeps its own snapshot and subscribes to the same event stream
    // itself.
    const stopListening = context.data.listen(({ details }) => {
        if (mountedSidebar) return;
        const sessionID = eventSessionID(details);
        if (sessionID) void refresh(sessionID, true);
    });

    const handleNotification = async (notification: SocketNotification): Promise<boolean> => {
        const target = notification.sessionId ?? currentSessionID(context);
        if (notification.sessionId && notification.sessionId !== currentSessionID(context))
            return false;
        if (notification.type === "toast") {
            const payload = notification.payload;
            context.ui.toast.show({
                title: typeof payload.title === "string" ? payload.title : undefined,
                message: String(payload.message ?? ""),
                variant:
                    payload.variant === "success" ||
                    payload.variant === "warning" ||
                    payload.variant === "error"
                        ? payload.variant
                        : "info",
                duration: typeof payload.duration === "number" ? payload.duration : undefined,
            });
            return true;
        }
        if (notification.type !== "action") return false;
        if (notification.payload.action === "show-status-dialog") {
            return showStatus(target);
        }
        if (notification.payload.action === "show-recomp-dialog") return showRecomp(target);
        if (notification.payload.action === "refresh-sidebar" && target) {
            if (mountedSidebar) mountedSidebar.refresh();
            else await refresh(target, true);
            log(`[magic-context] sidebar refresh requested for session ${target}`);
            return true;
        }
        if (notification.payload.action === "show-result-dialog") {
            await context.ui.dialog.alert({
                title: String(notification.payload.title ?? "Magic Context"),
                message: String(notification.payload.message ?? ""),
            });
            return true;
        }
        return false;
    };

    startNotificationSocket({
        getSessionId: () => currentSessionID(context),
        // Follow the shown session's own server, whose commands push its dialogs.
        getSessionDirectory: () => {
            const sessionID = currentSessionID(context);
            return sessionID ? directoryOf(sessionID) : null;
        },
        onNotification: handleNotification,
    });
    log("[magic-context] @cortexkit/opencode-magic-context v2 TUI setup");

    return () => {
        unregisterSlot();
        mountedSidebar?.dispose();
        mountedSidebar = null;
        statusDialog = null;
        stopListening();
        stopNotificationSocket();
        closeRpc();
        inflight.clear();
        refreshedAt.clear();
    };
}

export async function setup(context: V2TuiContext): Promise<() => void> {
    // The host publishes @opentui/solid in its runtime registry, but not the
    // jsx-runtime subpath. Use its renderer directly for the text fallback so
    // an installed plugin does not need a private copy of OpenTUI.
    return setupWithJsx(context, (type, props) => {
        const element = createElement(type);
        spread(element, props);
        return element;
    });
}

export default { id: "opencode-magic-context", setup };
