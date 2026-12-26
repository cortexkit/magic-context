export function synapseModelId(row: Record<string, unknown> | undefined): string | undefined {
    const id = row?.model_id ?? row?.model;
    return typeof id === "string" && id.length > 0 ? id : undefined;
}

export function selectSynapseModel(
    rows: readonly unknown[],
    task: "embed" | "rerank",
    legacyModel: string,
    configuredModel?: string,
): { row?: Record<string, unknown>; legacy: boolean } {
    const models = rows.filter(
        (row): row is Record<string, unknown> =>
            row !== null && typeof row === "object" && !Array.isArray(row),
    );
    // A mark for either task is evidence that the engine publishes defaults.
    const legacy =
        rows.length > 0 && models.every((row) => typeof row.default_for_task !== "string");
    const model = configuredModel ?? (legacy ? legacyModel : undefined);
    if (model) return { row: models.find((row) => synapseModelId(row) === model), legacy };
    const defaults = models.filter((row) => row.default_for_task === task);
    return { row: defaults.length === 1 ? defaults[0] : undefined, legacy };
}

export function synapseModelAdmitted(
    row: Record<string, unknown>,
    legacy: boolean,
    legacyCertified: boolean,
): boolean {
    // Synapse verifies a model on its first request, so even an enabled model may not yet be certified.
    return legacy && row.serving_admission === undefined
        ? legacyCertified
        : row.serving_admission === "enabled";
}
