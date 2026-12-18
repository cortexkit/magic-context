import type { MessageLike } from "./tag-messages";

/**
 * Extract the provider/model from the last assistant message in the array.
 * Used for early model-change detection before loadContextUsage.
 */
export function findLastAssistantModel(
    messages: MessageLike[],
): { providerID: string; modelID: string } | null {
    for (let i = messages.length - 1; i >= 0; i--) {
        // OpenCode message objects have providerID/modelID under info, though
        // our narrow MessageInfo type doesn't declare them.
        const info = messages[i].info as {
            role?: string;
            providerID?: string;
            modelID?: string;
        };
        if (info.role === "assistant" && info.providerID && info.modelID) {
            return { providerID: info.providerID, modelID: info.modelID };
        }
    }
    return null;
}

/**
 * Extract the selected model from the newest USER message in the array. This is
 * the model the outgoing request will ACTUALLY go to: OpenCode's loop resolves
 * the request model from `lastUser.model` (verified with the OpenCode
 * maintainer). On a mid-session model switch, the array ends with
 * `[..., OLD-model assistant, NEW user message]` (the new model has not
 * produced an assistant message yet), so the last ASSISTANT still carries the
 * OLD model while the newest USER carries the NEW one. Preferring this over the
 * last-assistant model is what stops the model-change detector from false-firing
 * on the switching turn.
 *
 * Note the role asymmetry in OpenCode's schema: user messages nest the model
 * under `info.model.{providerID,modelID}`, whereas assistant messages carry it
 * flat as `info.providerID`/`info.modelID`.
 */
export function findNewestUserModel(
    messages: MessageLike[],
): { providerID: string; modelID: string } | null {
    for (let i = messages.length - 1; i >= 0; i--) {
        const info = messages[i].info as {
            role?: string;
            model?: { providerID?: string; modelID?: string };
        };
        if (info.role !== "user") continue;
        // The NEWEST (last) user message is the one OpenCode resolves the
        // outgoing request model from (`lastUser.model`). Return its model, or
        // null if it carries none (do NOT keep scanning to an OLDER user, whose
        // model is not what this request goes to). A null return lets the caller
        // fall back to the last-assistant model.
        if (info.model?.providerID && info.model.modelID) {
            return { providerID: info.model.providerID, modelID: info.model.modelID };
        }
        return null;
    }
    return null;
}
