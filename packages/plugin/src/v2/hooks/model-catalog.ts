import type { SessionContext } from "./types";

/** Accept both a raw model array and the 2.0.5 `{ data }` list payload. */
export function catalogModels(
    listed: unknown,
    draftModel?: SessionContext["model"],
): Array<{
    id: string;
    providerID: string;
    limit: { context: number; input?: number; output?: number };
}> {
    const rows = Array.isArray(listed)
        ? listed
        : listed && typeof listed === "object" && Array.isArray((listed as { data?: unknown }).data)
          ? (listed as { data: unknown[] }).data
          : [];
    const models = rows.flatMap((row) => {
        if (!row || typeof row !== "object") return [];
        const model = row as {
            id?: unknown;
            providerID?: unknown;
            limit?: { context?: unknown; input?: number; output?: number };
        };
        if (typeof model.id !== "string" || typeof model.providerID !== "string") return [];
        const contextLimit = model.limit?.context;
        if (typeof contextLimit !== "number" || !Number.isFinite(contextLimit)) return [];
        return [
            {
                id: model.id,
                providerID: model.providerID,
                limit: { ...model.limit, context: contextLimit },
            },
        ];
    });
    const draftContextLimit = draftModel?.limit?.context;
    if (
        draftModel &&
        typeof draftContextLimit === "number" &&
        Number.isFinite(draftContextLimit) &&
        draftContextLimit > 0
    ) {
        const key = `${draftModel.providerID}/${draftModel.id}`;
        const byKey = new Map(models.map((model) => [`${model.providerID}/${model.id}`, model]));
        byKey.set(key, {
            id: draftModel.id,
            providerID: draftModel.providerID,
            limit: { ...draftModel.limit, context: draftContextLimit },
        });
        return [...byKey.values()];
    }
    return models;
}
