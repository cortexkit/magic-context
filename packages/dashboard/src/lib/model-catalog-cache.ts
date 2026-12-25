import type { ModelCatalogs, OpencodeEnrichment } from "./types";

export const MODEL_CATALOGS_CACHE_KEY = "magic-context.model-catalogs";

export function createCatalogGeneration() {
  let latest = 0;
  let latestLegacy = 0;
  return () => {
    const generation = ++latest;
    return (commit: () => void, hasLegacyModels = false) => {
      if (hasLegacyModels && generation >= latestLegacy) {
        latestLegacy = generation;
        commit();
      } else if (!hasLegacyModels && generation === latest) {
        commit();
      }
    };
  };
}

export function applyOpencodeEnrichment(
  catalogs: ModelCatalogs,
  enrichment: OpencodeEnrichment,
  storage: Pick<Storage, "setItem">,
): ModelCatalogs {
  return retainLoadedCatalogs(
    catalogs,
    { ...catalogs, opencode: enrichment.models, opencodeVariants: enrichment.variants },
    storage,
  );
}

export function loadCachedModelCatalogs(storage: Pick<Storage, "getItem">): ModelCatalogs {
  try {
    const parsed: unknown = JSON.parse(storage.getItem(MODEL_CATALOGS_CACHE_KEY) ?? "{}");
    if (!parsed || typeof parsed !== "object") return { opencode: [], pi: [], omp: [] };
    const catalogs = parsed as Partial<ModelCatalogs>;
    return {
      opencode: Array.isArray(catalogs.opencode) ? catalogs.opencode : [],
      pi: Array.isArray(catalogs.pi) ? catalogs.pi : [],
      omp: Array.isArray(catalogs.omp) ? catalogs.omp : [],
      ...(Array.isArray(catalogs.antigravity) ? { antigravity: catalogs.antigravity } : {}),
      ...(catalogs.opencodeVariants ? { opencodeVariants: catalogs.opencodeVariants } : {}),
    };
  } catch {
    return { opencode: [], pi: [], omp: [] };
  }
}

export function retainLoadedCatalogs(
  previous: ModelCatalogs,
  fresh: ModelCatalogs,
  storage: Pick<Storage, "setItem">,
): ModelCatalogs {
  const freshAntigravity = fresh.antigravity ?? [];
  const previousAntigravity = previous.antigravity ?? [];
  const merged: ModelCatalogs = {
    opencode: fresh.opencode.length ? fresh.opencode : previous.opencode,
    pi: fresh.pi.length ? fresh.pi : previous.pi,
    omp: fresh.omp.length ? fresh.omp : previous.omp,
    ...(freshAntigravity.length
      ? { antigravity: freshAntigravity }
      : previousAntigravity.length
        ? { antigravity: previousAntigravity }
        : {}),
    ...(fresh.opencodeVariants || previous.opencodeVariants
      ? {
          opencodeVariants: fresh.opencode.length
            ? fresh.opencodeVariants
            : previous.opencodeVariants,
        }
      : {}),
  };
  // Empty discovery is transient, not an authoritative removal of a provider's models.
  if (
    merged.opencode.length ||
    merged.pi.length ||
    merged.omp.length ||
    (merged.antigravity?.length ?? 0) > 0
  ) {
    try {
      storage.setItem(MODEL_CATALOGS_CACHE_KEY, JSON.stringify(merged));
    } catch {
      // In-memory models remain available when storage is disabled.
    }
  }
  return merged;
}
