import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import type { ContextDatabase } from "@magic-context/core/features/magic-context/storage";
import { getPendingOps } from "@magic-context/core/features/magic-context/storage";
import { executeFlushCounted } from "@magic-context/core/hooks/magic-context/execute-flush";
import { COMPACTION_OFF_COMMAND_UNAVAILABLE } from "../compaction-off-pi";
import {
	notePiFlushedChange,
	notePiFlushedToolTags,
	signalPiHistoryRefresh,
	signalPiPendingMaterialization,
	signalPiSystemPromptRefresh,
} from "../context-handler";
import { isPiAnthropicMessagesRoute } from "../kept-call-route-pi";
import { createCtxStatusSender, resolveSessionId } from "./pi-command-utils";

export function registerCtxFlushCommand(
	pi: ExtensionAPI,
	deps: {
		db: ContextDatabase;
		compactionOff?: boolean;
		signedThinkingHold?: "off" | "on";
	},
): void {
	pi.registerCommand("ctx-flush", {
		description:
			"Force pending Magic Context drops to materialize on the next provider call",
		handler: async (_args, ctx) => {
			const sendStatus = createCtxStatusSender(pi, ctx);
			const sessionId = resolveSessionId(ctx);
			if (!sessionId) {
				sendStatus({
					title: "/ctx-flush",
					text: "## /ctx-flush\n\nNo active Pi session is available.",
					level: "error",
				});
				return;
			}
			if (deps.compactionOff) {
				sendStatus({
					title: "/ctx-flush",
					text: COMPACTION_OFF_COMMAND_UNAVAILABLE,
					level: "warning",
				});
				return;
			}

			const pendingBefore = getPendingOps(deps.db, sessionId).length;
			const { message: result, dropped } = executeFlushCounted(
				deps.db,
				sessionId,
				{
					deferToTransform: deps.signedThinkingHold === "on",
					...(!isPiAnthropicMessagesRoute(
						ctx.model?.provider,
						ctx.model?.api,
					) && {
						onToolDrops: (tags: readonly number[]) =>
							notePiFlushedToolTags(sessionId, tags),
					}),
				},
			);

			// Mirrors OpenCode `hook.ts:438-441` `onFlush`: explicit
			// flush is a "force everything to refresh" semantic, so we
			// signal all THREE refresh sets:
			//   1. historyRefresh — flushing mutates persistent tag
			//      state (status, drop_mode), so message[0] needs to
			//      reflect the new state. Without this the cached
			//      prepared block would replay the pre-flush version.
			//   2. pendingMaterialization — guarantees pending ops
			//      materialize on the next pass even if scheduler
			//      decides "defer". Without this, /ctx-flush wouldn't
			//      actually force materialization unless usage already
			//      crossed the execute threshold (the whole point of
			//      the command).
			//   3. systemPromptRefresh — flushing should also re-read
			//      disk-backed adjuncts (project-docs, user-profile,
			//      key-files, sticky date). Otherwise an edit to
			//      ARCHITECTURE.md followed by /ctx-flush leaves the
			//      stale block until the next natural cache-busting
			//      turn.
			signalPiHistoryRefresh(sessionId);
			signalPiPendingMaterialization(sessionId);
			// The drops are already saved and every pass renders them, so the pass
			// that carries this flush is not held for signed thinking.
			if (dropped > 0) notePiFlushedChange(sessionId);
			signalPiSystemPromptRefresh(sessionId);

			const text =
				pendingBefore > 0
					? `## /ctx-flush\n\nFlushed ${pendingBefore} pending ops; next provider call will materialize.\n\n${result}`
					: `## /ctx-flush\n\n${result}`;
			sendStatus(
				{
					title: "/ctx-flush",
					text,
					level: result.startsWith("Error:") ? "error" : "success",
				},
				{ sessionId, pendingBefore, result },
			);
		},
	});
}
