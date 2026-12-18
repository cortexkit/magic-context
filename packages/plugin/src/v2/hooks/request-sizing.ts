import { estimateFinalWireInputTokens } from "../../hooks/magic-context/final-wire-token-estimate";
import { estimateTokens } from "../../hooks/magic-context/read-session-formatting";
import { applyCheckpointHead } from "./checkpoint-request-history";
import { untrimmedImageTokenOverhead } from "./image-budget";
import type { V2LkgCheckpointHead } from "./lkg-system";
import { adaptPayload, HEAD_IDS, projectRequestSizingMessages } from "./payload";
import type { SessionContext, V2Message } from "./types";

/** Use the same head replacement as delivery without editing the saved checkpoint. */
export function renderCheckpointForSizing(
    draft: SessionContext,
    messages: V2Message[],
    head: V2LkgCheckpointHead | null | undefined,
) {
    const sizingDraft = { ...draft, messages };
    if (head)
        applyCheckpointHead(sizingDraft, { ...head, checkpoint: structuredClone(head.checkpoint) });
    return sizingDraft;
}

export function latestDraftAssistantID(messages: readonly V2Message[]): string | undefined {
    for (let index = messages.length - 1; index >= 0; index--) {
        const message = messages[index];
        if (message?.role === "assistant" && message.id) return message.id;
    }
}

function adaptSizingMessages(draft: SessionContext) {
    return adaptPayload({
        ...draft,
        // The adapter excludes the synthetic heads by ID. Count them in the
        // sizing copy, since OpenCode still sends their content.
        messages: draft.messages.map((message) =>
            HEAD_IDS.some((id) => message.id === id) ? { ...message, id: undefined } : message,
        ),
    }).messages;
}

export function requestSizingInput(draft: SessionContext, budgetedMessages?: V2Message[]) {
    let toolDefinitionTokens = 0;
    for (const tool of Object.values(draft.tools)) {
        const schema = JSON.stringify(tool.input);
        if (schema === undefined)
            throw new Error("Checkpoint request has an unserializable tool schema");
        toolDefinitionTokens += estimateTokens(tool.description) + estimateTokens(schema);
    }
    return {
        messages: budgetedMessages
            ? projectRequestSizingMessages(draft, budgetedMessages)
            : adaptSizingMessages(draft),
        toolDefinitionTokens,
        systemPromptTokens: estimateTokens(JSON.stringify(draft.system)),
        providerID: draft.model.providerID,
        modelID: draft.model.id,
        agentName: draft.agent,
        sessionId: draft.sessionID,
    };
}

export function estimateCheckpointRequest(
    draft: SessionContext,
    budgetedMessages?: V2Message[],
    sizeUntrimmed = false,
) {
    return estimateFinalWireInputTokens(
        requestSizingInput(draft, budgetedMessages),
        sizeUntrimmed ? untrimmedImageTokenOverhead(draft.messages) : undefined,
    );
}

/**
 * The text a checkpoint adds around the history head when it takes the head's
 * place after the shared transform (applyCheckpointHead): the checkpoint
 * message with its summary emptied, since the head's own text fills it. A pass
 * in overflow or model-shrink recovery adds this to the request it counts
 * before sending. Undefined when it cannot be counted.
 */
export function estimateCheckpointFraming(
    draft: SessionContext,
    checkpoint: V2Message,
    submitted: string,
): number | undefined {
    const framing = structuredClone(checkpoint);
    for (const part of framing.content)
        if (part.type === "text" && typeof part.text === "string")
            part.text = part.text.replace(
                `<summary>\n${submitted}\n</summary>`,
                "<summary>\n\n</summary>",
            );
    try {
        const estimate = estimateFinalWireInputTokens({
            messages: adaptPayload({ ...draft, messages: [framing] }).messages,
            toolDefinitionTokens: 0,
            systemPromptTokens: 0,
            providerID: draft.model.providerID,
            modelID: draft.model.id,
            agentName: draft.agent,
            sessionId: draft.sessionID,
        });
        return estimate.pressureTokens ?? estimate.tokens;
    } catch {
        return undefined;
    }
}
