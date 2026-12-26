import type { RerankConfig } from "@magic-context/core/config/schema/magic-context";
import { synapseRerankHasNoModel } from "@magic-context/core/features/magic-context/search-rerank";

/** Do not echo routing or credential strings: hosted errors and config summaries must be safe to share. */
export async function rerankConfigSummary(
    config: RerankConfig | undefined,
    projectRoot: string,
    connectionFile?: string,
): Promise<string> {
    if (config?.provider === "remote") {
        return `Reranking: remote (explicit ctx_search only; timeout ${config.timeout_ms}ms, top_n ${config.top_n}; credentials hidden)`;
    }
    if (config?.provider === "off") return "Reranking: off";
    if (await synapseRerankHasNoModel(projectRoot, connectionFile)) {
        return "Reranking: local Synapse has no ranking model that accepts requests";
    }
    return "Reranking: local Synapse (default; explicit ctx_search only)";
}
