import {
    getMeasuredToolDefinitionTokens,
    getToolDefinitionMeasurementSignature,
} from "../features/magic-context/tool-definition-tokens";
import {
    providerMass,
    resolveDecisionCalibration,
} from "../hooks/magic-context/decision-calibration";
import {
    getMessageUpdatedAssistantInfo,
    getSessionProperties,
} from "../hooks/magic-context/event-payloads";
import { estimateRefusedMessageTokens } from "../hooks/magic-context/final-wire-token-estimate";
import {
    isProviderSizeRefusal,
    ProviderRefusalCounts,
    type ProviderRefusalPass,
} from "../hooks/magic-context/provider-refusal-count";
import { estimateTokens } from "../hooks/magic-context/read-session-formatting";
import type { MessageLike } from "../hooks/magic-context/tag-messages";
import { BoundedSessionMap } from "../shared/bounded-session-map";

export class OpenCode1RefusalCounts extends ProviderRefusalCounts {
    private readonly failedMessages = new BoundedSessionMap<true>(1000);
    private readonly chatRoutes = new BoundedSessionMap<{
        model: string;
        agent: string;
    }>(1000);
    private readonly conversations = new WeakMap<ProviderRefusalPass, readonly MessageLike[]>();

    captureMessages(pass: ProviderRefusalPass, messages: readonly MessageLike[]): void {
        this.conversations.set(pass, messages);
    }

    recordChatRoute(sessionID: string, providerID: string, modelID: string, agent: string): void {
        const model = `${providerID}/${modelID}`;
        const previous = this.chatRoutes.get(sessionID);
        // Stricter than the shared rule, and deliberately so: OpenCode 2, Pi and Oh My
        // Pi keep a count across a model selected away and back with no request in
        // between, because neither the refused model nor the history changed. Here the
        // route is also the key to the measured tool definitions, so any change of
        // route drops the evidence. Both are safe; do not align the others to this.
        if (previous && previous.model !== model) this.forget(sessionID);
        this.chatRoutes.set(sessionID, { model, agent });
    }

    removeSession(sessionID: string): void {
        this.forget(sessionID);
        this.chatRoutes.delete(sessionID);
    }

    protected override settle(sessionID: string): void {
        // The messages kept for the envelope are part of the frozen request too.
        const pass = this.latest(sessionID);
        if (pass) this.conversations.delete(pass);
        super.settle(sessionID);
    }

    captureSessionEnvelope(
        sessionID: string,
        providerID: string,
        modelID: string,
        system: readonly string[],
    ): void {
        const route = this.chatRoutes.get(sessionID);
        if (route?.model === `${providerID}/${modelID}`)
            this.captureEnvelope(sessionID, providerID, modelID, route.agent, system);
    }

    captureEnvelope(
        sessionID: string,
        providerID: string,
        modelID: string,
        agent: string | undefined,
        system: readonly string[],
    ): void {
        const pass = this.latest(sessionID);
        const messages = pass && this.conversations.get(pass);
        if (!pass || !messages) return;
        // The system hook runs after the messages hook. Keep its strings and
        // the route's already measured tool total before another turn changes them.
        this.conversations.delete(pass);
        if (!system.some((text) => text.length > 0)) return;
        if (!getToolDefinitionMeasurementSignature(providerID, modelID, agent, sessionID)) return;
        const tools = getMeasuredToolDefinitionTokens(providerID, modelID, agent, sessionID);
        if (tools === undefined) return;
        const systemParts = system.slice();
        const calibration = resolveDecisionCalibration(providerID, modelID);
        pass.freeze(`${providerID}/${modelID}`, () => {
            const raw = { system: estimateTokens(systemParts.join("\n")), prose: 0, tools };
            for (const message of messages) {
                const count = estimateRefusedMessageTokens(message);
                raw.prose += count.conversation;
                raw.tools += count.toolCall;
            }
            return providerMass(raw, calibration);
        });
    }

    observeEvent(type: string, properties: unknown): void {
        if (type === "session.compacted" || type === "message.removed") {
            const session = getSessionProperties(properties)?.sessionID;
            if (session) this.forget(session);
            return;
        }
        if (type === "session.idle") {
            const session = getSessionProperties(properties)?.sessionID;
            if (session) this.endRun(session);
            return;
        }
        // session.error can arrive after a new pass has been prepared and does
        // not identify which assistant message failed.
        if (type !== "message.updated") return;
        const info = getMessageUpdatedAssistantInfo(properties);
        if (!info?.messageID) return;
        const pass = this.latest(info.sessionID, info.completedAt);
        if (!pass) return;
        if (!info.error && info.finish && info.finish !== "error") {
            this.forget(info.sessionID);
            return;
        }
        // The host also applies this label to tool schema validation errors.
        if (
            !info.providerID ||
            !info.modelID ||
            !isProviderSizeRefusal(info.error, { trustOverflowLabel: false })
        )
            return;
        const key = `${info.sessionID}\0${info.messageID}`;
        if (this.failedMessages.get(key)) return;
        this.failedMessages.set(key, true);
        this.refusal(info.sessionID, `${info.providerID}/${info.modelID}`, pass);
    }
}
