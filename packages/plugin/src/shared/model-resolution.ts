export type ModelHarness = "opencode" | "pi" | "omp";

export interface ResolvedModelEntry {
    /** Canonical provider/model reference used for identity and model selection. */
    model: string;
    /** OpenCode variant or Pi thinking level, selected for the active entry only. */
    qualifier?: string;
    /** Config location that supplied this attempt, for accurate failure diagnostics. */
    sourceConfigKey?: string;
}

export type ModelInput = string | ResolvedModelEntry;

type ConfigRecord = Record<string, unknown>;

function asRecord(value: unknown): ConfigRecord | undefined {
    return typeof value === "object" && value !== null && !Array.isArray(value)
        ? (value as ConfigRecord)
        : undefined;
}

function readString(value: unknown): string | undefined {
    if (typeof value !== "string") return undefined;
    const trimmed = value.trim();
    return trimmed.length > 0 ? trimmed : undefined;
}

function hasOwn(record: ConfigRecord, key: string): boolean {
    return Object.hasOwn(record, key);
}

function resolveHarnessBlock(
    container: ConfigRecord | undefined,
    harness: ModelHarness,
): ConfigRecord | undefined {
    const selected = harness === "omp" ? (container?.omp ?? container?.pi) : container?.[harness];
    return asRecord(selected);
}

function sourceHarness(container: ConfigRecord | undefined, harness: ModelHarness): ModelHarness {
    return harness === "omp" && container?.omp == null ? "pi" : harness;
}

/**
 * Collapses the string and object spellings of a harness model entry into the
 * same model identity. Qualifiers stay separate because they alter an attempt,
 * not the configured model identity.
 */
export function normalizeModelEntry(
    entry: unknown,
    harness: ModelHarness,
): ResolvedModelEntry | undefined {
    if (typeof entry === "string") {
        const model = readString(entry);
        return model ? { model } : undefined;
    }

    const objectEntry = asRecord(entry);
    if (!objectEntry) return undefined;
    const model = readString(objectEntry.model);
    if (!model) return undefined;

    const qualifier = readString(
        objectEntry[harness === "opencode" ? "variant" : "thinking_level"],
    );
    return qualifier ? { model, qualifier } : { model };
}

/**
 * Split a `provider/model` reference at its first slash. Both sides must be
 * non-blank after trimming; the model id may itself contain slashes
 * (`lemonade/GLM-4.7-Flash-GGUF/main`). Every host reads model references
 * through this one rule, so a reference the doctor accepts is one the runtime
 * can dispatch.
 */
export function splitProviderModel(
    ref: string,
): { providerID: string; modelID: string } | undefined {
    const slash = ref.indexOf("/");
    if (slash < 0) return undefined;
    const providerID = ref.slice(0, slash).trim();
    const modelID = ref.slice(slash + 1).trim();
    return providerID && modelID ? { providerID, modelID } : undefined;
}

/**
 * Whether a configured primary model can be dispatched on this harness. OMP
 * also accepts its `@role` selectors (expanded by its child CLI, not by a
 * provider registry) as a primary; no other host has a bare model form.
 */
export function isDispatchablePrimaryModel(model: string, harness: ModelHarness): boolean {
    return splitProviderModel(model) !== undefined || (harness === "omp" && model.startsWith("@"));
}

function isValidModelReference(entry: ResolvedModelEntry): boolean {
    return splitProviderModel(entry.model) !== undefined;
}

function sameAttempt(a: ResolvedModelEntry, b: ResolvedModelEntry): boolean {
    return a.model === b.model && a.qualifier === b.qualifier;
}

/**
 * Resolves a configured fallback list in declaration order. Attempts are
 * deduplicated by model plus qualifier: the same model with distinct
 * qualifiers remains two intentional attempts.
 */
export function resolveFallbackEntries(
    value: unknown,
    harness: ModelHarness,
): ResolvedModelEntry[] {
    const values = Array.isArray(value) ? value : value === undefined ? [] : [value];
    const resolved: ResolvedModelEntry[] = [];
    for (const value of values) {
        const entry = normalizeModelEntry(value, harness);
        if (!entry || !isValidModelReference(entry)) continue;
        if (resolved.some((candidate) => sameAttempt(candidate, entry))) continue;
        resolved.push(entry);
    }
    return resolved;
}

function resolvePrimaryEntry(args: {
    entry: unknown;
    defaultQualifier: unknown;
    harness: ModelHarness;
}): ResolvedModelEntry | undefined {
    const entry = normalizeModelEntry(args.entry, args.harness);
    if (!entry) return undefined;
    const qualifier = entry.qualifier ?? readString(args.defaultQualifier);
    return qualifier ? { ...entry, qualifier } : entry;
}

export interface ResolvedHistorianModel {
    primary?: ResolvedModelEntry;
    fallbacks: ResolvedModelEntry[];
}

/**
 * Resolve historian model attempts from the selected harness block. OMP uses
 * its own block when present and falls back to Pi when it is absent.
 */
export function resolveHistorianModel(
    config: unknown,
    harness: ModelHarness,
): ResolvedHistorianModel {
    const historian = asRecord(asRecord(config)?.historian);
    const block = resolveHarnessBlock(historian, harness);
    if (!block) return { fallbacks: [] };
    const source = `historian.${sourceHarness(historian, harness)}`;
    const primary = resolvePrimaryEntry({
        entry: block.model,
        defaultQualifier: block[harness === "opencode" ? "variant" : "thinking_level"],
        harness,
    });
    const fallbacks = resolveFallbackEntries(block.fallback_models, harness);

    return {
        primary: primary ? { ...primary, sourceConfigKey: `${source}.model` } : undefined,
        fallbacks: fallbacks.map((entry) => ({
            ...entry,
            sourceConfigKey: `${source}.fallback_models`,
        })),
    };
}

export interface ResolvedDreamerTaskModel {
    primary?: ResolvedModelEntry;
    fallbacks: ResolvedModelEntry[];
    /**
     * Config key of an effective primary that is set but is not a usable
     * `provider/model` reference. The task must not run: its fallbacks or the
     * session model would silently stand in for a model the user named.
     */
    malformedPrimaryKey?: string;
    schedule?: string;
    timeoutMinutes?: number;
    promotionThreshold?: number;
}

/**
 * Resolve a dreamer task from one harness subtree. Model selection is task →
 * harness default for every task, compress-cues included. Scheduling remains
 * at dreamer.tasks.<task>.
 */
export function resolveDreamerTaskModel(args: {
    config: unknown;
    harness: ModelHarness;
    task: string;
}): ResolvedDreamerTaskModel {
    const dreamer = asRecord(asRecord(args.config)?.dreamer);
    const harnessBlock = resolveHarnessBlock(dreamer, args.harness);
    const taskBlock = asRecord(asRecord(harnessBlock?.tasks)?.[args.task]);
    const schedulingTask = asRecord(asRecord(dreamer?.tasks)?.[args.task]);
    if (!harnessBlock) {
        return {
            fallbacks: [],
            schedule: readString(schedulingTask?.schedule),
            timeoutMinutes:
                typeof taskBlock?.timeout_minutes === "number"
                    ? taskBlock.timeout_minutes
                    : undefined,
            promotionThreshold:
                typeof schedulingTask?.promotion_threshold === "number"
                    ? schedulingTask.promotion_threshold
                    : undefined,
        };
    }

    const taskQualifier = taskBlock?.[args.harness === "opencode" ? "variant" : "thinking_level"];
    // A task override without its own qualifier borrows the harness default's
    // qualifier, whether written beside `model` or inside the default entry object.
    const harnessQualifier =
        harnessBlock[args.harness === "opencode" ? "variant" : "thinking_level"] ??
        normalizeModelEntry(harnessBlock.model, args.harness)?.qualifier;
    const taskHasModel = taskBlock !== undefined && hasOwn(taskBlock, "model");
    const taskHasFallbacks = taskBlock !== undefined && hasOwn(taskBlock, "fallback_models");
    const primarySource = taskHasModel ? taskBlock?.model : harnessBlock.model;
    const fallbackSource = taskHasFallbacks
        ? taskBlock?.fallback_models
        : harnessBlock.fallback_models;
    const source = `dreamer.${sourceHarness(dreamer, args.harness)}`;
    const primary = resolvePrimaryEntry({
        entry: primarySource,
        defaultQualifier: taskQualifier ?? harnessQualifier,
        harness: args.harness,
    });
    const fallbacks = resolveFallbackEntries(fallbackSource, args.harness);
    const primaryKey = taskHasModel ? `${source}.tasks.${args.task}.model` : `${source}.model`;

    return {
        primary: primary ? { ...primary, sourceConfigKey: primaryKey } : undefined,
        ...(primary && !isDispatchablePrimaryModel(primary.model, args.harness)
            ? { malformedPrimaryKey: primaryKey }
            : {}),
        fallbacks: fallbacks.map((entry) => ({
            ...entry,
            sourceConfigKey: taskHasFallbacks
                ? `${source}.tasks.${args.task}.fallback_models`
                : `${source}.fallback_models`,
        })),
        schedule: readString(schedulingTask?.schedule),
        timeoutMinutes:
            typeof taskBlock?.timeout_minutes === "number" ? taskBlock.timeout_minutes : undefined,
        promotionThreshold:
            typeof schedulingTask?.promotion_threshold === "number"
                ? schedulingTask.promotion_threshold
                : undefined,
    };
}

export interface MalformedModelReference {
    /** Config key of the entry, e.g. `dreamer.opencode.tasks.curate.model`. */
    configKey: string;
    agent: "historian" | "dreamer";
    /** `primary` is an agent's or task's own model; `fallback` one fallback entry. */
    slot: "primary" | "fallback";
    /** Dreamer task that owns the setting; absent for a harness-wide setting. */
    task?: string;
}

function configuredModelText(entry: unknown): string | undefined {
    return typeof entry === "string" ? readString(entry) : readString(asRecord(entry)?.model);
}

function collectMalformedModelReferences(args: {
    block: ConfigRecord;
    prefix: string;
    agent: MalformedModelReference["agent"];
    harness: ModelHarness;
    task?: string;
    found: MalformedModelReference[];
}): void {
    const owner = { agent: args.agent, ...(args.task ? { task: args.task } : {}) };
    // A blank or absent model is an intentional default, never a diagnostic.
    const primary = configuredModelText(args.block.model);
    if (primary && !isDispatchablePrimaryModel(primary, args.harness)) {
        args.found.push({ configKey: `${args.prefix}.model`, slot: "primary", ...owner });
    }
    const fallbacks = args.block.fallback_models;
    const entries = Array.isArray(fallbacks)
        ? fallbacks
        : fallbacks === undefined
          ? []
          : [fallbacks];
    entries.forEach((entry, index) => {
        const model = configuredModelText(entry);
        if (!model || splitProviderModel(model)) return;
        args.found.push({
            configKey: Array.isArray(fallbacks)
                ? `${args.prefix}.fallback_models[${index}]`
                : `${args.prefix}.fallback_models`,
            slot: "fallback",
            ...owner,
        });
    });
}

/**
 * Every set model reference the given harness reads that is not a usable
 * `provider/model` reference, for startup notices and doctor. It walks the
 * same harness block the resolvers select (OMP inherits the Pi block only
 * when it has none of its own) and skips a disabled historian or dreamer.
 */
export function findMalformedModelReferences(
    config: unknown,
    harness: ModelHarness,
): MalformedModelReference[] {
    const found: MalformedModelReference[] = [];
    for (const agent of ["historian", "dreamer"] as const) {
        const container = asRecord(asRecord(config)?.[agent]);
        const block = resolveHarnessBlock(container, harness);
        if (!block || container?.disable === true) continue;
        const prefix = `${agent}.${sourceHarness(container, harness)}`;
        collectMalformedModelReferences({ block, prefix, agent, harness, found });
        if (agent !== "dreamer") continue;
        for (const [task, value] of Object.entries(asRecord(block.tasks) ?? {})) {
            const taskBlock = asRecord(value);
            if (!taskBlock) continue;
            const taskPrefix = `${prefix}.tasks.${task}`;
            collectMalformedModelReferences({
                block: taskBlock,
                prefix: taskPrefix,
                agent,
                harness,
                task,
                found,
            });
        }
    }
    return found;
}

const PROVIDER_MODEL_FORMAT =
    'is not a "provider/model" reference: write it as a provider id, a slash, then the model id';

/**
 * One diagnostic line. It names the config key and the required format but
 * never repeats the configured value, which may come from a substituted file.
 */
export function formatMalformedModelReference(ref: MalformedModelReference): string {
    const consequence =
        ref.slot === "fallback"
            ? "This fallback entry is ignored."
            : ref.agent === "historian"
              ? "Until it is fixed the historian ignores it, so it may run on a fallback model, on the session's model, or not at all."
              : ref.task
                ? `Until it is fixed the ${ref.task} dreamer task is skipped.`
                : "Until it is fixed every dreamer task that uses this default model is skipped.";
    return `${ref.configKey} ${PROVIDER_MODEL_FORMAT}. ${consequence}`;
}

/** The skip reason recorded for a dreamer task whose effective primary is malformed. */
export function formatMalformedPrimarySkipReason(configKey: string): string {
    return `${configKey} ${PROVIDER_MODEL_FORMAT}; the task does not run until it is fixed`;
}

/** The startup notice listing every malformed reference, one per line. */
export function formatMalformedModelReferencesNotice(
    refs: readonly MalformedModelReference[],
): string {
    const subject =
        refs.length === 1
            ? "A model setting in magic-context.jsonc is"
            : `${refs.length} model settings in magic-context.jsonc are`;
    return [
        `⚠️ Magic Context: ${subject} not "provider/model".`,
        ...refs.map((ref) => `  ${formatMalformedModelReference(ref)}`),
    ].join("\n");
}

/**
 * Keep non-model agent settings at their original level while replacing only
 * OpenCode's model-resolution fields with the executing harness's primary.
 */
export function resolveOpenCodeAgentOverrides(agent: unknown): Record<string, unknown> {
    const source = asRecord(agent);
    if (!source) return {};
    const {
        model: _model,
        fallback_models: _fallbackModels,
        variant: _variant,
        thinking_level: _thinking,
        opencode,
        pi,
        omp,
        tasks,
        ...rest
    } = source;
    const primary = resolvePrimaryEntry({
        entry: asRecord(opencode)?.model,
        defaultQualifier: asRecord(opencode)?.variant,
        harness: "opencode",
    });
    return {
        ...rest,
        ...(primary ? { model: primary.model } : {}),
        ...(primary?.qualifier ? { variant: primary.qualifier } : {}),
    };
}

export function resolveHistorianAgentOverrides(agent: unknown): Record<string, unknown> {
    return {
        maxTokens: 32_000,
        ...resolveOpenCodeAgentOverrides(agent),
    };
}
