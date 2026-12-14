import { describe, expect, test } from "bun:test";
import { embeddingModelsMatch } from "./embedding-model-match";

// Separator spellings of the same vendor boundary (issue 1122): a relay may
// serve `BAAI/bge-m3` while the catalog id is `baai-bge-m3`. The first case is
// the red control — it fails without the `/`-to-`-` base normalization.
describe("embeddingModelsMatch vendor-separator spellings (issue 1122)", () => {
    test("accepts a Vendor/Model separator spelling of a hyphenated id", () => {
        expect(embeddingModelsMatch("BAAI/bge-m3", "baai-bge-m3")).toBe(true);
        expect(embeddingModelsMatch("baai-bge-m3", "BAAI/bge-m3")).toBe(true);
    });
    test("keeps accepting prefix add/drop across separators", () => {
        expect(embeddingModelsMatch("private/openrouter/nvidia/x", "nvidia/x")).toBe(true);
        expect(embeddingModelsMatch("BAAI/bge-m3", "bge-m3")).toBe(true);
    });
    test("still refuses a genuine substitution", () => {
        expect(embeddingModelsMatch("text-embedding-v4", "text-embedding-v3")).toBe(false);
        expect(embeddingModelsMatch("bge-large-zh", "bge-m3")).toBe(false);
    });
    test("still refuses a differing :tag when a / is in the name", () => {
        expect(embeddingModelsMatch("BAAI/bge-m3:aaa", "baai-bge-m3:bbb")).toBe(false);
        expect(embeddingModelsMatch("BAAI/bge-m3:free", "baai-bge-m3:free")).toBe(true);
    });
});
