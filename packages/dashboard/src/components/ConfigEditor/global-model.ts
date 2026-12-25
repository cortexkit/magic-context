export type GlobalModelAgent = "historian" | "dreamer";
export type GlobalModelHarness = "opencode" | "pi" | "omp" | "antigravity";

export interface ApplyGlobalModelSelection {
  model: string;
  fallbackModels?: string[];
  applyTo: GlobalModelAgent[];
}

const ALL_HARNESSES: readonly GlobalModelHarness[] = ["opencode", "pi", "omp", "antigravity"];
const ALL_AGENTS: readonly GlobalModelAgent[] = ["historian", "dreamer"];
const QUALIFIER_KEYS: Record<GlobalModelHarness, "variant" | "thinking_level" | "effort"> = {
  opencode: "variant",
  pi: "thinking_level",
  omp: "thinking_level",
  antigravity: "effort",
};

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Unique sorted provider prefixes (`provider` before the first `/`) from model IDs. */
export function extractProviderPrefixes(models: string[]): string[] {
  const providers = new Set<string>();
  for (const raw of models) {
    const model = raw.trim();
    const slash = model.indexOf("/");
    if (slash <= 0 || slash === model.length - 1) continue;
    const provider = model.slice(0, slash).trim();
    const rest = model.slice(slash + 1).trim();
    if (provider && rest) providers.add(provider);
  }
  return [...providers].sort();
}

/** Keep only `provider/*` models when a provider is selected; otherwise return all models. */
export function filterModelsByProvider(models: string[], provider: string | undefined): string[] {
  const selected = provider?.trim() ?? "";
  if (!selected) return models;
  const prefix = `${selected}/`;
  return models.filter((model) => model.startsWith(prefix));
}

/**
 * Copy one model selection into every requested agent's harness blocks
 * (`opencode`, `pi`, `omp`, `antigravity`) while preserving existing
 * qualifiers (`variant` / `thinking_level` / `effort`), dreamer tasks, and
 * unrelated config fields.
 */
export function applyGlobalModelToConfig(
  formData: Record<string, unknown>,
  selection: ApplyGlobalModelSelection,
): Record<string, unknown> {
  const next: Record<string, unknown> = { ...formData };
  const model = selection.model.trim();
  if (!model) return next;

  const applyTo = new Set(selection.applyTo ?? []);
  const fallbacks = (selection.fallbackModels ?? [])
    .map((entry) => entry.trim())
    .filter((entry) => entry.length > 0);

  for (const agent of ALL_AGENTS) {
    if (!applyTo.has(agent)) continue;
    const existingAgent = isRecord(formData[agent]) ? formData[agent] : {};
    const nextAgent: Record<string, unknown> = { ...existingAgent };

    for (const harness of ALL_HARNESSES) {
      const existingHarness = isRecord(existingAgent[harness]) ? existingAgent[harness] : {};
      const nextHarness: Record<string, unknown> = { ...existingHarness };
      const qualifierKey = QUALIFIER_KEYS[harness];
      const existingModel = existingHarness.model;
      const entryQualifier =
        isRecord(existingModel) && typeof existingModel[qualifierKey] === "string"
          ? existingModel[qualifierKey]
          : undefined;

      nextHarness.model =
        entryQualifier && entryQualifier.length > 0
          ? { model, [qualifierKey]: entryQualifier }
          : model;
      if (fallbacks.length > 0) nextHarness.fallback_models = [...fallbacks];
      nextAgent[harness] = nextHarness;
    }

    next[agent] = nextAgent;
  }

  return next;
}
