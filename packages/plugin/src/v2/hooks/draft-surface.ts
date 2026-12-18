import {
    type RequestToolsFingerprint,
    v2RequestToolsFingerprint,
} from "../../features/magic-context/request-tool-definitions";
import { recordToolDefinitionSet } from "../../features/magic-context/tool-definition-tokens";
import { resolveCtxReduceAvailabilityFromMessages } from "../../hooks/magic-context/ctx-reduce-availability";
import { recordToolParameters } from "../../hooks/magic-context/dropped-input-guard";
import { bindSystemDateOutput } from "../../hooks/magic-context/system-date-refresh";
import type { createSystemPromptHashHandler } from "../../hooks/magic-context/system-prompt-hash";
import type { PromptSurfaceConfig } from "../../shared/prompt-surface";
import { ACTIVE_TOOL_IDS, type PromptSurfaceRuntime } from "../../shared/prompt-surface-runtime";
import { DREAMER_ONLY_MEMORY_TOOL_NAMES } from "../../tools/ctx-memory/constants";
import { CTX_NOTE_DESCRIPTION, withoutSmartNoteText } from "../../tools/ctx-note/constants";
import { CTX_NOTE_LIGHT_DESCRIPTION } from "../../tools/light-descriptions";
import { applyJsonSchemaParameterDescriptions } from "../../tools/parameter-descriptions";
import type { SessionContext } from "./types";

export function removeDreamerOnlyTools(
    draft: SessionContext,
    ids: readonly (typeof DREAMER_ONLY_MEMORY_TOOL_NAMES)[number][] = DREAMER_ONLY_MEMORY_TOOL_NAMES,
): void {
    if (!draft.tools) return;
    for (const id of ids) delete draft.tools[id];
}

/** Rewrite Magic Context ctx_* tool descriptions for this draft's model. */
export function applyV2PromptSurfaceTools(
    draft: SessionContext,
    runtime: PromptSurfaceRuntime,
    config: PromptSurfaceConfig | undefined,
    smartNotesEnabled = true,
): void {
    if (!draft.tools) return;
    const modelKey = `${draft.model.providerID}/${draft.model.id}`;
    const registration = runtime.resolveRegistration(config, modelKey);
    for (const id of ACTIVE_TOOL_IDS) {
        const tool = draft.tools[id];
        if (!tool) continue;
        tool.description =
            id === "ctx_note" && !smartNotesEnabled
                ? withoutSmartNoteText(
                      registration.preset === "light"
                          ? CTX_NOTE_LIGHT_DESCRIPTION
                          : CTX_NOTE_DESCRIPTION,
                  )
                : registration.descriptionFor(id, tool.description);
        applyJsonSchemaParameterDescriptions(
            id,
            tool.input,
            registration.preset,
            smartNotesEnabled,
        );
    }
}

/**
 * Measure the tool definitions visible to this session's context hook.
 *
 * OpenCode 1 measures the same thing through its `tool.definition` hook; OpenCode 2 has no such
 * hook, but the request draft carries the whole tool set, so the draft is the measurement seam.
 * This runs after the per-model descriptions have been applied, so what is counted is what goes on
 * the wire, and it is keyed by the same {provider, model, agent} triple the status and sidebar
 * handlers look the measurement up by.
 *
 * The draft is the request's exact tool set, so it replaces the route's measured set and becomes
 * this session's figure: a tool an earlier request carried, or another session's request carried,
 * does not count toward this request's size.
 *
 * Measuring changes no served byte. The names-only measurement hash remains attribution;
 * the separate request-definition hash is captured by the managed context hook.
 */
export function recordV2ToolDefinitions(draft: SessionContext): void {
    if (!draft.tools) return;
    const tools: Array<{ id: string; description: string; parameters: unknown }> = [];
    for (const [id, tool] of Object.entries(draft.tools)) {
        if (!tool) continue;
        // The execute hook sees only the tool name, so keep the parameter names
        // for the dropped-input refusal to list.
        recordToolParameters(id, tool.input);
        tools.push({
            id,
            description: typeof tool.description === "string" ? tool.description : "",
            parameters: tool.input,
        });
    }
    recordToolDefinitionSet(
        draft.model.providerID,
        draft.model.id,
        draft.agent,
        tools,
        draft.sessionID,
    );
}

/**
 * Fingerprint the tools this draft sends, for the signed-thinking release on
 * prefix-bound models (request-tools-release.ts). It reads the draft after
 * Magic Context's own description edits, like the measurement above, so only a
 * later plugin hook or a host filter can change the wire without changing it.
 */
export function v2DraftRequestToolsFingerprint(draft: SessionContext): RequestToolsFingerprint {
    return v2RequestToolsFingerprint(draft.tools ?? {}, draft.messages);
}

/**
 * Run the system-prompt handler over one context draft and write its result back.
 *
 * The handler only compares and records the system-prompt hash once the session's
 * ctx_reduce verdict is frozen, because that verdict chooses the guidance text.
 * When nothing has frozen the verdict yet in this process, the handler falls
 * back to reading the first user message from OpenCode 1's `message` table. On
 * OpenCode 2 that read never succeeds (its store has a different schema), so
 * without freezing the verdict here first, the first pass after every restart
 * left the verdict provisional and skipped the hash comparison. A restart that changed the system
 * prompt then sent the new prompt on that first pass (so the provider cache was
 * lost there anyway) and only detected the change on the second pass, whose
 * separate HARD fold rebuilt the cache a second time.
 *
 * Freeze from the host-filtered tool set before either shared handler can fall
 * back to the v1 tables. OC2 has already applied agent and session permissions
 * to draft.tools; its adapted messages carry no v1 tools map. Freezing from
 * roles alone therefore advertised a denied ctx_reduce as callable. Only the
 * first resolved user pass decides: later tool/agent changes cannot change
 * the guidance or tags mid-session. A draft with no user message remains
 * provisional, as before.
 */
export async function applyV2SystemPrompt(
    systemPrompt: Pick<ReturnType<typeof createSystemPromptHashHandler>, "handler">,
    draft: Pick<SessionContext, "sessionID" | "model" | "messages" | "system" | "tools">,
): Promise<void> {
    resolveCtxReduceAvailabilityFromMessages(
        draft.sessionID,
        draft.messages.map((message) => ({
            info: {
                role: message.role,
                tools: { ctx_reduce: Object.hasOwn(draft.tools, "ctx_reduce") },
            },
        })),
    );
    const system = { system: draft.system.map((part) => String(part.text ?? "")) };
    bindSystemDateOutput(system.system, () => {
        draft.system.splice(
            0,
            draft.system.length,
            ...system.system.map((text, index) => ({
                ...draft.system[index],
                type: "text",
                text,
            })),
        );
    });
    await systemPrompt.handler(
        {
            sessionID: draft.sessionID,
            dateRefreshRequest: draft,
            model: { providerID: draft.model.providerID, modelID: draft.model.id },
        },
        system,
    );
    const originals = [...draft.system];
    draft.system.splice(
        0,
        draft.system.length,
        ...system.system.map((text, index) => ({
            ...originals[index],
            type: "text",
            text,
        })),
    );
}
