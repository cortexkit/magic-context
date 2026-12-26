import { expect, spyOn, test } from "bun:test";
import { SubcClient } from "@cortexkit/subc-client";
import empty from "@magic-context/core/features/magic-context/testdata/synapse-models-list/nothing-installed.json";
import { rerankConfigSummary } from "./rerank-summary";

test("doctor rerank summary never prints credentials or routing strings", async () => {
    const key = "FAKE_RERANK_DOCTOR_KEY_765";
    const summary = await rerankConfigSummary(
        {
            provider: "remote",
            endpoint: `https://invalid/${key}`,
            api_key: key,
            model: key,
            timeout_ms: 1500,
            top_n: 20,
        },
        "/repo",
    );
    expect(summary).toBe(
        "Reranking: remote (explicit ctx_search only; timeout 1500ms, top_n 20; credentials hidden)",
    );
    expect(summary).not.toContain(key);
    expect(
        await rerankConfigSummary({ provider: "off", timeout_ms: 1500, top_n: 20 }, "/repo"),
    ).toBe("Reranking: off");
});

test("doctor distinguishes an answered listing without a reranker from an absent engine", async () => {
    const call = (async () => empty.response) as SubcClient["call"];
    const service = { call } as SubcClient;
    const connect = spyOn(SubcClient, "connect")
        .mockResolvedValueOnce(service)
        .mockRejectedValueOnce(new Error("unavailable"));
    const request = spyOn(service, "call");
    try {
        expect(await rerankConfigSummary(undefined, "/repo", "doctor-empty")).toBe(
            "Reranking: local Synapse has no ranking model that accepts requests",
        );
        expect(request).toHaveBeenCalledWith(
            "synapse",
            "models.list",
            {},
            {
                targetKind: "management_surface",
                timeoutMs: 1500,
                identity: { project_root: "/repo", harness: "magic-context", session: "doctor" },
            },
        );
        expect(await rerankConfigSummary(undefined, "/repo", "doctor-absent")).toContain(
            "local Synapse (default",
        );
    } finally {
        request.mockRestore();
        connect.mockRestore();
    }
});
