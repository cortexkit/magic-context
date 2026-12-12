import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { withContentLanguageDirective } from "@magic-context/core/agents/language-directive";
import { getCompartments } from "@magic-context/core/features/magic-context/compartment-storage";
import type { ContextDatabase } from "@magic-context/core/features/magic-context/storage";
import {
	clearEmergencyRecovery,
	isWrapupInProgress,
} from "@magic-context/core/features/magic-context/storage-meta-persisted";
import { COMPARTMENT_STRUCTURAL_SYSTEM_PROMPT } from "@magic-context/core/hooks/magic-context/compartment-prompt";
import { executeContextRecompWithResult } from "@magic-context/core/hooks/magic-context/compartment-runner";
import {
	type PartialRecompRange,
	snapRangeToCompartments,
} from "@magic-context/core/hooks/magic-context/compartment-runner-partial-recomp";
import type { RawMessageProvider } from "@magic-context/core/hooks/magic-context/read-session-chunk";
import { describeError } from "@magic-context/core/shared/error-message";
import { sessionLog } from "@magic-context/core/shared/logger";
import type { ModelInput } from "@magic-context/core/shared/model-resolution";
import { isRecord } from "@magic-context/core/shared/record-type-guard";
import type { SubagentRunner } from "@magic-context/core/shared/subagent-runner";
import { COMPACTION_OFF_COMMAND_UNAVAILABLE } from "../compaction-off-pi";
import {
	signalPiDeferredHistoryRefresh,
	signalPiDeferredMaterialization,
} from "../context-handler";
import { ensureProjectRegisteredFromPiDirectory } from "../embedding-bootstrap";
import {
	isPiOrdinalAlignmentUnanchored,
	piRawOrdinalOffsetSource,
	resolvePiOrdinalAlignmentForContext,
} from "../pi-ordinal-alignment";
import { createPiHistorianClient } from "../pi-recomp-client-shared";
import { stagePiRecompMarker } from "../pi-recomp-marker";
import { isPiRecompInFlight, spawnPiRecompRun } from "../pi-recomp-runner";
import {
	readPiSessionMessagePage,
	readPiSessionSnapshot,
} from "../read-session-pi";
import { updateStatusLine } from "../status-line";
import { createCtxStatusSender, resolveSessionId } from "./pi-command-utils";

interface RecompConfirmation {
	timestamp: number;
	argsKey: string;
}

const confirmationBySession = new Map<string, RecompConfirmation>();
const RECOMP_CONFIRMATION_WINDOW_MS = 60_000;
const RECOMP_USAGE = [
	"Usage:",
	"- `/ctx-recomp` — full rebuild from message 1 to the protected tail",
	"- `/ctx-recomp <start>-<end>` — partial rebuild of a message range (e.g. `/ctx-recomp 1-11322`)",
	"- `/ctx-recomp --upgrade` — upgrade legacy v1 compartments to v2 layout (Wave 3 runner)",
].join("\n");

export interface CtxRecompRuntimeDeps {
	db: ContextDatabase;
	runner: SubagentRunner;
	historianModel: string | undefined;
	historianChunkTokens: number;
	historianFallbacks?: readonly ModelInput[];
	historianTimeoutMs?: number;
	historianMaxOutputTokens?: number;
	historianThinkingLevel?: string;
	language?: string;
	memoryEnabled: boolean;
	autoPromote: boolean;
	foldIntoCategoryEntry: boolean;
	compactionOff?: boolean;
}

export interface RegisterCtxRecompDeps extends CtxRecompRuntimeDeps {
	resolveRuntimeDeps?: (ctx: { cwd: string }) => CtxRecompRuntimeDeps;
}

export function registerCtxRecompCommand(
	pi: ExtensionAPI,
	deps: RegisterCtxRecompDeps,
): void {
	pi.registerCommand("ctx-recomp", {
		description:
			"Rebuild Magic Context compartments from raw Pi session history",
		handler: async (args, ctx) => {
			const sendStatus = createCtxStatusSender(pi, ctx);
			const sessionId = resolveSessionId(ctx);
			if (!sessionId) {
				sendStatus({
					title: "/ctx-recomp",
					text: "## Magic Recomp\n\nNo active Pi session is available.",
					level: "error",
				});
				return;
			}
			const currentDeps = deps.resolveRuntimeDeps?.(ctx) ?? deps;
			if (currentDeps.compactionOff) {
				sendStatus({
					title: "/ctx-recomp",
					text: COMPACTION_OFF_COMMAND_UNAVAILABLE,
					level: "warning",
				});
				return;
			}

			const parsed = parseRecompArgs(args);
			if (parsed.kind === "error") {
				sendStatus({
					title: "/ctx-recomp",
					text: `## Magic Recomp — Invalid Arguments\n\n${parsed.message}`,
					level: "error",
				});
				return;
			}

			if (parsed.kind === "upgrade") {
				sendStatus({
					title: "/ctx-recomp",
					text: executeRecompUpgradeStub(currentDeps.db, sessionId),
					level: "info",
					rpcDisplay: "dialog",
				});
				return;
			}

			if (!currentDeps.historianModel) {
				sendStatus({
					title: "/ctx-recomp",
					text: "## Magic Recomp\n\n/ctx-recomp is unavailable because the active harness's historian model is not configured.",
					level: "error",
				});
				return;
			}

			const argsKey =
				parsed.kind === "partial"
					? `${parsed.range.start}-${parsed.range.end}`
					: "";
			const now = Date.now();
			const confirmation = confirmationBySession.get(sessionId);
			const confirmed =
				confirmation !== undefined &&
				now - confirmation.timestamp < RECOMP_CONFIRMATION_WINDOW_MS &&
				confirmation.argsKey === argsKey;

			if (!confirmed) {
				const warning = buildConfirmationWarning(
					currentDeps.db,
					sessionId,
					parsed,
				);
				if (!warning.confirmable) confirmationBySession.delete(sessionId);
				else confirmationBySession.set(sessionId, { timestamp: now, argsKey });
				sendStatus({
					title: "/ctx-recomp",
					text: warning.text,
					level: warning.confirmable ? "warning" : "error",
				});
				return;
			}

			if (isWrapupInProgress(currentDeps.db, sessionId)) {
				sendStatus({
					title: "/ctx-recomp",
					text: "## Magic Recomp\n\n/ctx-wrapup is already compacting this session. Wait for it to finish, then try `/ctx-recomp` again.",
					level: "warning",
				});
				return;
			}

			if (isPiRecompInFlight(sessionId)) {
				sendStatus({
					title: "/ctx-recomp",
					text: "## Magic Recomp\n\nA recomp or upgrade is already running for this session in the background. Wait for it to finish, then try again.",
					level: "warning",
				});
				return;
			}

			confirmationBySession.delete(sessionId);
			// A partial recomp addresses stored ordinals; refuse it while they
			// cannot be placed on this branch. A full recomp rebuilds every
			// compartment from the branch it reads, so it may still run.
			if (
				parsed.kind === "partial" &&
				isPiOrdinalAlignmentUnanchored(
					resolvePiOrdinalAlignmentForContext(currentDeps.db, sessionId, ctx),
				)
			) {
				sendStatus({
					title: "/ctx-recomp",
					text: "## Magic Recomp\n\nThis session's history numbering can't be verified right now, so a partial recomp can't place its range. A full `/ctx-recomp` rebuilds the history from the current branch.",
					level: "warning",
				});
				return;
			}
			sendStatus({
				title: "/ctx-recomp",
				text:
					parsed.kind === "partial"
						? `## Magic Recomp\n\nPartial recomp started for range ${parsed.range.start}-${parsed.range.end}.`
						: "## Magic Recomp\n\nRecomp started. Rebuilding the compressed history from raw session history now; saved memories are kept as they are.",
				level: "info",
			});

			const cwd = ctx.cwd;
			const fallbackModelId = ctx.model
				? `${ctx.model.provider}/${ctx.model.id}`
				: undefined;
			const offsetSource = piRawOrdinalOffsetSource(currentDeps.db, sessionId);
			const snapshot = readPiSessionSnapshot(ctx, offsetSource);
			// The projection copies text but can still share nested tool arguments with the host.
			for (const { parts } of snapshot.rawMessages) {
				for (const part of parts) {
					if (
						isRecord(part) &&
						part.type === "tool" &&
						isRecord(part.state) &&
						isRecord(part.state.input)
					) {
						part.state.input = structuredClone(part.state.input);
					}
				}
			}
			const provider = {
				readMessages: () => snapshot.rawMessages,
			} satisfies RawMessageProvider;

			// The command context can follow a session switch while the rebuild
			// still belongs to the session that supplied its snapshot. A missing
			// current ID does not establish that the session changed.
			const loggedStatusSkips = new Set<string>();
			const canShowStatus = () => {
				const activeSessionId = resolveSessionId(ctx);
				if (activeSessionId === undefined || activeSessionId === sessionId)
					return true;
				if (!loggedStatusSkips.has(activeSessionId)) {
					loggedStatusSkips.add(activeSessionId);
					sessionLog(
						sessionId,
						`/ctx-recomp: status not shown (rebuild session=${sessionId}, current session=${activeSessionId})`,
					);
				}
				return false;
			};

			// Detached: the recomp runs in the background so the Pi REPL stays
			// responsive (parity with OpenCode's `void runManagedRecomp`). The
			// command handler returns right after this call. Provider registration,
			// the `recomp` status-line flag, shutdown-drain tracking, and cleanup
			// are owned by spawnPiRecompRun.
			spawnPiRecompRun({
				sessionId,
				provider,
				onStatusChange: () => {
					if (!canShowStatus()) return;
					updateStatusLine(ctx, {
						db: currentDeps.db,
						projectIdentity: cwd,
					});
				},
				work: async (signal) => {
					const detachedSendStatus = createCtxStatusSender(
						pi,
						ctx,
						signal,
						canShowStatus,
					);
					const result = await executeContextRecompWithResult(
						{
							client: createPiHistorianClient({
								runner: currentDeps.runner,
								model: currentDeps.historianModel as string,
								systemPrompt: withContentLanguageDirective(
									COMPARTMENT_STRUCTURAL_SYSTEM_PROMPT,
									currentDeps.language,
									{ preserveUserQuotes: true },
								),
								fallbackModels: currentDeps.historianFallbacks,
								timeoutMs: currentDeps.historianTimeoutMs,
								maxOutputTokens: currentDeps.historianMaxOutputTokens,
								thinkingLevel: currentDeps.historianThinkingLevel,
								directory: cwd,
								accountingSessionId: sessionId,
								signal,
								notify: (text) => {
									detachedSendStatus({
										title: "/ctx-recomp",
										text,
										level: inferLevel(text),
									});
								},
							}) as never,
							db: currentDeps.db,
							sessionId,
							model: currentDeps.historianModel,
							historianChunkTokens: currentDeps.historianChunkTokens,
							readRecompPublicationInput: (from, to) =>
								signal.aborted
									? []
									: readPiSessionMessagePage(
											ctx,
											from - 1,
											to - from + 1,
											to,
											offsetSource,
										),
							directory: cwd,
							historianTimeoutMs: currentDeps.historianTimeoutMs,
							memoryEnabled: currentDeps.memoryEnabled,
							autoPromote: currentDeps.autoPromote,
							foldIntoCategoryEntry: currentDeps.foldIntoCategoryEntry,
							// Embedding substrate: register before the recomp publish
							// path computes chunk embeddings, else rebuilt rows get
							// none and drop out of ctx_search semantic results.
							ensureProjectRegistered: ensureProjectRegisteredFromPiDirectory,
							// The shared runner tries only these configured fallbacks;
							// the live session model is not an extra configured attempt.
							fallbackModels: currentDeps.historianFallbacks,
							language: currentDeps.language,
							fallbackModelId,
						},
						parsed.kind === "partial" ? { range: parsed.range } : {},
					);
					if (signal.aborted) return;
					if (result.published) {
						// A successful recomp resolves the overflow that may have armed
						// needs_emergency_recovery — clear it so the flag stops force-
						// bumping pressure to 95% every later pass (parity with
						// OpenCode runManagedRecomp). detectedContextLimit is left intact.
						try {
							clearEmergencyRecovery(currentDeps.db, sessionId);
						} catch (recoveryError) {
							sessionLog(
								sessionId,
								`/ctx-recomp: clearEmergencyRecovery failed (continuing): ${describeError(recoveryError).brief}`,
							);
						}
						// Deferred staging lets the native marker and history refresh ride
						// the next genuine bust. The detached run must not mutate getBranch
						// or force materialization eagerly because either could alter an
						// otherwise cache-stable pass. This mirrors the historian's
						// deferred publish signals.
						try {
							stagePiRecompMarker({
								db: currentDeps.db,
								sessionId,
								branchEntries: snapshot.branchEntries,
							});
						} catch (markerError) {
							sessionLog(
								sessionId,
								`/ctx-recomp: marker staging failed (recomp already published; continuing): ${describeError(markerError).brief}`,
							);
						}
						signalPiDeferredHistoryRefresh(sessionId);
						signalPiDeferredMaterialization(sessionId);
					}
					detachedSendStatus({
						title: "/ctx-recomp",
						text: result.message,
						level: inferLevel(result.message),
					});
				},
			});
		},
	});
}

function parseRecompArgs(
	raw: string,
):
	| { kind: "full" }
	| { kind: "partial"; range: PartialRecompRange }
	| { kind: "upgrade" }
	| { kind: "error"; message: string } {
	const trimmed = raw.trim();
	if (trimmed.length === 0) return { kind: "full" };
	if (trimmed === "--upgrade") return { kind: "upgrade" };
	const match = trimmed.match(/^(\d+)\s*-\s*(\d+)$/);
	if (!match) {
		return {
			kind: "error",
			message: `Invalid /ctx-recomp arguments: \`${trimmed}\`.\n\n${RECOMP_USAGE}`,
		};
	}
	const start = Number.parseInt(match[1], 10);
	const end = Number.parseInt(match[2], 10);
	if (start < 1)
		return { kind: "error", message: `Start must be >= 1 (got ${start}).` };
	if (end < start)
		return {
			kind: "error",
			message: `End must be >= start (got ${start}-${end}).`,
		};
	return { kind: "partial", range: { start, end } };
}

function executeRecompUpgradeStub(
	db: ContextDatabase,
	sessionId: string,
): string {
	const legacyCount = getCompartments(db, sessionId).filter(
		(compartment) => compartment.legacy === 1,
	).length;
	if (legacyCount === 0) {
		return "## Magic Recomp Upgrade\n\nNothing to upgrade: this session has no legacy compartments.";
	}

	return [
		"## Magic Recomp Upgrade",
		"",
		`Found ${legacyCount} legacy compartment${legacyCount === 1 ? "" : "s"} for this session.`,
		"The `--upgrade` flag is deprecated. Run `/ctx-recomp` to rebuild them in the current format.",
	].join("\n");
}

function buildConfirmationWarning(
	db: ContextDatabase,
	sessionId: string,
	parsed: { kind: "full" } | { kind: "partial"; range: PartialRecompRange },
): { text: string; confirmable: boolean } {
	const compartments = getCompartments(db, sessionId);
	if (parsed.kind === "partial") {
		const snap = snapRangeToCompartments(compartments, parsed.range);
		if ("error" in snap)
			return {
				text: `## Magic Recomp — Failed\n\n${snap.error}`,
				confirmable: false,
			};
		return {
			confirmable: true,
			text: [
				"## ⚠️ Partial Recomp Confirmation Required",
				"",
				`Requested range: \`${parsed.range.start}-${parsed.range.end}\``,
				`Snapped to compartment boundaries: **messages ${snap.snapStart}-${snap.snapEnd}**`,
				`This will rebuild ${snap.rangeCompartments.length} compartment(s).`,
				`Preserved outside range: ${snap.priorCompartments.length + snap.tailCompartments.length} compartment(s).`,
				"Facts will not be re-extracted.",
				"",
				`**To confirm, run \`/ctx-recomp ${parsed.range.start}-${parsed.range.end}\` again within 60 seconds.**`,
			].join("\n"),
		};
	}

	return {
		confirmable: true,
		text: [
			"## ⚠️ Recomp Confirmation Required",
			"",
			`You currently have **${compartments.length}** compartments.`,
			"Running /ctx-recomp will **rebuild the compressed history** from raw session history. Saved memories are not changed.",
			"",
			"This operation may take a long time and will consume historian-model tokens.",
			"",
			"**To confirm, run `/ctx-recomp` again within 60 seconds.**",
		].join("\n"),
	};
}

function inferLevel(text: string): "info" | "success" | "warning" | "error" {
	const lower = text.toLowerCase();
	if (lower.includes("failed") || lower.includes("error")) return "error";
	if (lower.includes("confirmation") || lower.includes("⚠️")) return "warning";
	if (lower.includes("complete")) return "success";
	return "info";
}
