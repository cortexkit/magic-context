import { ompModelIdToCanonical, piModelIdToCanonical } from "../../lib/model-ids";

export type Harness = "opencode" | "pi" | "omp" | "antigravity";

export function modelCatalogForHarness(
  catalogs: Partial<Record<Harness, string[]>>,
  harness: Harness,
): string[] {
  if (harness === "antigravity") return catalogs.antigravity ?? [];
  const entries = catalogs[harness] ?? [];
  const canonicalize =
    harness === "pi" ? piModelIdToCanonical : harness === "omp" ? ompModelIdToCanonical : undefined;
  return [...new Set(canonicalize ? entries.map(canonicalize) : entries)];
}

export type OpenCodeModelEntry = string | { model: string; variant?: string };
export type PiModelEntry = string | { model: string; thinking_level?: string };
export type AntigravityModelEntry = string | { model: string; effort?: string };
export type ModelEntry = OpenCodeModelEntry | PiModelEntry | AntigravityModelEntry;

export const PI_THINKING_LEVELS = [
  "off",
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
] as const;
export const OMP_THINKING_LEVELS = [...PI_THINKING_LEVELS, "inherit", "auto"] as const;
export const ANTIGRAVITY_EFFORT_LEVELS = ["none", "low", "medium", "high", "xhigh", "max"] as const;

export function thinkingLevelsForHarness(harness: Harness): readonly string[] {
  if (harness === "antigravity") return ANTIGRAVITY_EFFORT_LEVELS;
  return harness === "omp" ? OMP_THINKING_LEVELS : PI_THINKING_LEVELS;
}

export function qualifierKeyForHarness(harness: Harness): "variant" | "thinking_level" | "effort" {
  if (harness === "opencode") return "variant";
  if (harness === "antigravity") return "effort";
  return "thinking_level";
}

export function qualifierLabelForHarness(harness: Harness): string {
  if (harness === "opencode") return "Variant";
  if (harness === "antigravity") return "Effort";
  return "Thinking level";
}

export function record(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

export function modelId(value: unknown): string | undefined {
  if (typeof value === "string") return value;
  const candidate = record(value).model;
  return typeof candidate === "string" ? candidate : undefined;
}

export function modelQualifier(value: unknown, harness: Harness): string | undefined {
  const candidate = record(value)[qualifierKeyForHarness(harness)];
  return typeof candidate === "string" ? candidate : undefined;
}

export function modelEntryWithModel(
  value: unknown,
  harness: Harness,
  model: string | undefined,
): ModelEntry | undefined {
  if (!model) return undefined;
  const qualifier = modelQualifier(value, harness);
  return qualifier ? modelEntryWithQualifier(model, harness, qualifier) : model;
}

export function modelEntryWithQualifier(
  value: unknown,
  harness: Harness,
  qualifier: string | undefined,
): ModelEntry | undefined {
  const model = modelId(value);
  if (!model) return undefined;
  if (!qualifier) return model;
  if (harness === "opencode") return { model, variant: qualifier };
  if (harness === "antigravity") return { model, effort: qualifier };
  return { model, thinking_level: qualifier };
}

export function fallbackEntries(value: unknown): ModelEntry[] {
  return Array.isArray(value)
    ? value.filter((entry): entry is ModelEntry => Boolean(modelId(entry)))
    : [];
}
