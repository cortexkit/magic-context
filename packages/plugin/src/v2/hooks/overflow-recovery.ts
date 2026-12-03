import {
    detectOverflow,
    isProviderRateLimit,
} from "../../features/magic-context/overflow-detection";
import {
    type ContextDatabase,
    getOverflowState,
    recordDetectedContextLimit,
    recordOverflowDetected,
} from "../../features/magic-context/storage";
import { resolveOpenCodeOverflowLimit } from "../../hooks/magic-context/event-resolvers";
import {
    holdOverflowResendHint,
    noteServedRecoveryForOverflowHint,
    PROVIDER_OVERFLOW_NOTICE,
} from "../../hooks/magic-context/provider-overflow-notice";
import { isProviderSizeRefusal } from "../../hooks/magic-context/provider-refusal-count";
import { BoundedSessionMap } from "../../shared/bounded-session-map";
import { pushLiveNotification } from "../../shared/rpc-notifications";
import { hiddenTerminalError } from "./hidden-terminal-error";

type Model = { providerID: string; id: string };
interface PrimaryRequest {
    model: Model;
    assistantMessageID?: string;
    observed: boolean;
}

/** Terminal events may arrive without a context pass; check the host's parent link before notifying. */
export function notifyV2ProviderOverflow(
    sessionID: string,
    openReader: () => { isSubagent(id: string): boolean | null; close(): void },
): void {
    try {
        const reader = openReader();
        try {
            if (reader.isSubagent(sessionID) !== false) return;
        } finally {
            reader.close();
        }
    } catch {
        return;
    }
    if (holdOverflowResendHint(sessionID)) return;
    pushLiveNotification(
        "toast",
        { message: PROVIDER_OVERFLOW_NOTICE, variant: "error" },
        sessionID,
    );
}

/** Match each error report to the request that failed, not a later model selection. */
export class V2OverflowRecovery {
    private readonly requests = new BoundedSessionMap<PrimaryRequest>(1000);

    constructor(
        private readonly deps: {
            database: () => ContextDatabase | null;
            compactionOff: boolean;
            isHidden: (sessionID: string) => boolean;
            onInputTokens?: (sessionID: string, inputTokens: number, limit: number) => void;
            onOverflow?: (sessionID: string) => void;
            onProviderRefused?: (
                sessionID: string,
                modelKey: string,
                assistantMessageID?: string,
            ) => void;
        },
    ) {}

    begin(input: {
        sessionID: string;
        kind: string;
        model: Model;
        assistantMessageID?: string;
    }): void {
        if (input.kind !== "primary" || this.deps.isHidden(input.sessionID)) return;
        const prior = this.requests.get(input.sessionID);
        // HTTP retries for the same assistant step and model reuse its request entry.
        if (
            input.assistantMessageID &&
            prior?.assistantMessageID === input.assistantMessageID &&
            prior.model.providerID === input.model.providerID &&
            prior.model.id === input.model.id
        )
            return;
        this.requests.set(input.sessionID, {
            model: { ...input.model },
            assistantMessageID: input.assistantMessageID,
            observed: false,
        });
    }

    forget(sessionID: string): void {
        this.requests.delete(sessionID);
        noteServedRecoveryForOverflowHint(sessionID);
    }

    observeTerminal(
        event: {
            type?: string;
            data?: { sessionID?: string; assistantMessageID?: string; error?: unknown };
        },
        readStep: (
            sessionID: string,
            messageID?: string,
        ) =>
            | {
                  id: string;
                  model?: Model;
                  error?: unknown;
              }
            | undefined,
    ): void {
        if (
            !["session.step.failed", "session.execution.failed", "session.error"].includes(
                event.type ?? "",
            )
        )
            return;
        const sessionID = event.data?.sessionID;
        if (!sessionID || this.deps.isHidden(sessionID)) return;
        const error =
            event.type === "session.step.failed" ? event.data?.error : hiddenTerminalError(event);
        if (error === undefined) return;
        const prior = this.requests.get(sessionID);
        const sizeRefusal = isProviderSizeRefusal(error);
        if (
            prior?.observed ||
            isProviderRateLimit(error) ||
            (!sizeRefusal && !detectOverflow(error).isOverflow)
        )
            return;
        const messageID = event.data?.assistantMessageID;
        const step = readStep(sessionID, messageID);
        if (!step) return;
        // Execution errors have no step id. A later successful/in-flight assistant
        // is not evidence that the old failure belongs to that newer request.
        const durable = !!messageID || (!!step.error && detectOverflow(step.error).isOverflow);
        if (!durable && !isProviderSizeRefusal(step.error)) return;
        if (!prior && step.model)
            this.begin({
                sessionID,
                kind: "primary",
                model: step.model,
                assistantMessageID: step.id,
            });
        const request = this.requests.get(sessionID);
        if (!request) return;
        this.observe({
            sessionID,
            error,
            model: step?.model ?? request.model,
            assistantMessageID: messageID ?? step?.id,
            durable,
        });
    }

    observe(input: {
        sessionID: string;
        model: Model;
        assistantMessageID?: string;
        error: unknown;
        status?: number;
        kind?: string;
        durable?: boolean;
        skipMeasured?: boolean;
    }): void {
        if (!this.requests.has(input.sessionID) && input.kind === "primary")
            this.begin({ ...input, kind: "primary" });
        const request = this.requests.get(input.sessionID);
        if (
            !request ||
            request.observed ||
            this.deps.isHidden(input.sessionID) ||
            request.model.providerID !== input.model.providerID ||
            request.model.id !== input.model.id ||
            (input.assistantMessageID &&
                request.assistantMessageID &&
                input.assistantMessageID !== request.assistantMessageID)
        )
            return;
        if (input.status === 429 || isProviderRateLimit(input.error)) return;
        const reportedError =
            typeof input.error === "string" && input.status !== undefined
                ? {
                      status: input.status,
                      responseBody: input.error,
                      data: { responseBody: input.error },
                  }
                : input.error;
        const modelKey = `${input.model.providerID}/${input.model.id}`;
        if (!this.deps.compactionOff && !input.skipMeasured && isProviderSizeRefusal(reportedError))
            this.deps.onProviderRefused?.(input.sessionID, modelKey, input.assistantMessageID);
        if (input.durable === false) return;
        const detection = detectOverflow(reportedError);
        if (!detection.isOverflow) return;
        const db = this.deps.database();
        if (!db) return;
        const reportedLimit = resolveOpenCodeOverflowLimit(
            detection,
            input.model.providerID,
            input.model.id,
            { db, sessionID: input.sessionID },
        );
        if (this.deps.compactionOff) {
            if (reportedLimit)
                recordDetectedContextLimit(
                    db,
                    input.sessionID,
                    reportedLimit,
                    modelKey,
                    detection.reportedLimitProvenance,
                );
        } else {
            recordOverflowDetected(
                db,
                input.sessionID,
                reportedLimit,
                modelKey,
                "provider_overflow",
                detection.reportedLimitProvenance,
                detection.reportedInputTokens,
            );
        }
        // If the durable write fails, another error report must be able to retry it.
        request.observed = true;
        if (!this.deps.compactionOff) this.deps.onOverflow?.(input.sessionID);
        if (!this.deps.compactionOff && detection.reportedInputTokens)
            this.deps.onInputTokens?.(
                input.sessionID,
                detection.reportedInputTokens,
                getOverflowState(db, input.sessionID, modelKey).detectedContextLimit,
            );
    }
}
