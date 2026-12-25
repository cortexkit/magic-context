import { describe, expect, it } from "bun:test";
import {
  applyOpencodeEnrichment,
  createCatalogGeneration,
  loadCachedModelCatalogs,
  retainLoadedCatalogs,
} from "./model-catalog-cache";
import type { ModelCatalogs } from "./types";

describe("model catalog cache", () => {
  it("keeps an older successful legacy list when a newer refresh gives no list", async () => {
    const start = createCatalogGeneration();
    const storage = { setItem: () => {} };
    const empty = { opencode: [], pi: [], omp: [] };
    let catalog = empty as ModelCatalogs;
    const refresh = async (reply: Promise<ModelCatalogs>) => {
      const accept = start();
      const fresh = await reply;
      accept(() => {
        catalog = retainLoadedCatalogs(catalog, fresh, storage);
      }, fresh.opencode.length > 0);
    };
    const older = refresh(Promise.resolve({ ...empty, opencode: ["p/a", "p/b"] }));
    const pending = Promise.withResolvers<ModelCatalogs>();
    const newer = refresh(pending.promise);
    await older;
    expect(catalog.opencode).toEqual(["p/a", "p/b"]);
    pending.resolve(empty);
    await newer;
    expect(catalog.opencode).toEqual(["p/a", "p/b"]);
  });

  it("discards an enhancement after a newer catalog fetch starts", () => {
    const start = createCatalogGeneration();
    const first = start();
    const second = start();
    const storage = { setItem: () => {} };
    let catalog: ModelCatalogs = { opencode: ["p/a", "p/b"], pi: ["pi/m"], omp: ["omp/m"] };
    const enrichment = { models: ["p/a", "p/b"], variants: { "p/a": ["high"] } };
    first(() => {
      catalog = applyOpencodeEnrichment(catalog, enrichment, storage);
    });
    expect(catalog.opencodeVariants).toBeUndefined();
    second(() => {
      catalog = applyOpencodeEnrichment(catalog, enrichment, storage);
    });
    expect(catalog).toEqual({
      opencode: ["p/a", "p/b"],
      opencodeVariants: { "p/a": ["high"] },
      pi: ["pi/m"],
      omp: ["omp/m"],
    });
  });
  it("does not persist an empty discovery as final", () => {
    const entries = new Map<string, string>();
    const storage = {
      getItem: (key: string) => entries.get(key) ?? null,
      setItem: (key: string, value: string) => {
        entries.set(key, value);
      },
    };
    const empty = { opencode: [], pi: [], omp: [] };
    expect(retainLoadedCatalogs(empty, empty, storage)).toEqual(empty);
    expect(entries.size).toBe(0);
    const warm = { opencode: ["opencode/big-pickle"], pi: ["anthropic/claude"], omp: [] };
    retainLoadedCatalogs(empty, warm, storage);
    expect(loadCachedModelCatalogs(storage).opencode).toEqual(["opencode/big-pickle"]);
    const retained = retainLoadedCatalogs(warm, empty, storage);
    expect(retained).toEqual(warm);
    expect(loadCachedModelCatalogs(storage)).toEqual(warm);
  });

  it("preserves optional Antigravity catalogs across cache loads and refreshes", () => {
    const entries = new Map<string, string>();
    const storage = {
      getItem: (key: string) => entries.get(key) ?? null,
      setItem: (key: string, value: string) => {
        entries.set(key, value);
      },
    };
    const empty = { opencode: [], pi: [], omp: [] };
    const withAntigravity = {
      ...empty,
      antigravity: ["gemini-4-carbon-low", "companion/ocgo-deepseek-v4.1-flash-low"],
    };

    retainLoadedCatalogs(empty, withAntigravity, storage);
    expect(loadCachedModelCatalogs(storage)).toEqual(withAntigravity);

    const retained = retainLoadedCatalogs(withAntigravity, empty, storage);
    expect(retained.antigravity).toEqual([
      "gemini-4-carbon-low",
      "companion/ocgo-deepseek-v4.1-flash-low",
    ]);
    expect("antigravity" in loadCachedModelCatalogs({ getItem: () => null })).toBe(false);
  });
});
