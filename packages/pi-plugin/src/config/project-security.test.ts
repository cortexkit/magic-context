import { describe, expect, it } from "bun:test";

import { stripUnsafeProjectConfigFields } from "@magic-context/core/config/project-security";

describe("Pi project config security", () => {
	it("strips language from project config", () => {
		const raw: Record<string, unknown> = {
			language: "tr",
			dreamer: { model: "x" },
		};
		const warnings = stripUnsafeProjectConfigFields(raw);

		expect(raw.language).toBeUndefined();
		expect(raw.dreamer).toEqual({ model: "x" });
		expect(warnings.join("\n")).toContain(
			"Ignoring language from project config",
		);
	});

	it("strips fail_closed_blocking from project config", () => {
		const raw: Record<string, unknown> = {
			fail_closed_blocking: false,
			dreamer: { model: "x" },
		};
		const warnings = stripUnsafeProjectConfigFields(raw);

		expect(raw.fail_closed_blocking).toBeUndefined();
		expect(raw.dreamer).toEqual({ model: "x" });
		expect(warnings.join("\n")).toContain("fail_closed_blocking");
	});

	it("strips compaction.enabled from project config (only-key case)", () => {
		const raw: Record<string, unknown> = {
			compaction: { enabled: false },
			dreamer: { model: "x" },
		};
		const warnings = stripUnsafeProjectConfigFields(raw);
		const compaction = raw.compaction as Record<string, unknown>;

		expect("enabled" in compaction).toBe(false);
		expect(raw.compaction).toEqual({});
		expect(raw.dreamer).toEqual({ model: "x" });
		expect(warnings.join("\n")).toContain("compaction.enabled");
	});

	it("strips compaction.enabled but keeps a sibling key (field-scoped)", () => {
		const raw: Record<string, unknown> = {
			compaction: { enabled: false, futureSibling: 1 },
		};
		const warnings = stripUnsafeProjectConfigFields(raw);
		const compaction = raw.compaction as Record<string, unknown>;

		expect("enabled" in compaction).toBe(false);
		expect(compaction.futureSibling).toBe(1);
		expect(warnings.join("\n")).toContain("compaction.enabled");
	});

	it("strips embedding.dimensions from project config (user-tier only)", () => {
		const raw: Record<string, unknown> = {
			embedding: { model: "text-embedding-3-small", dimensions: 4096 },
			dreamer: { model: "x" },
		};
		const warnings = stripUnsafeProjectConfigFields(raw);
		const embedding = raw.embedding as Record<string, unknown>;

		// Field-scoped: the width is gone, the block and its safe siblings survive.
		expect("dimensions" in embedding).toBe(false);
		expect(embedding).toEqual({ model: "text-embedding-3-small" });
		expect(raw.dreamer).toEqual({ model: "x" });
		expect(warnings.join("\n")).toContain("embedding.dimensions");
	});

	it("strips provider_error_patterns from project config", () => {
		const raw: Record<string, unknown> = {
			provider_error_patterns: { cold_request: ["too large to resume"] },
			dreamer: { model: "x" },
		};
		const warnings = stripUnsafeProjectConfigFields(raw);

		expect("provider_error_patterns" in raw).toBe(false);
		expect(raw.dreamer).toEqual({ model: "x" });
		expect(warnings.join("\n")).toContain("provider_error_patterns");
	});

	it("strips input_cap from project config", () => {
		const raw: Record<string, unknown> = {
			input_cap: 350_000,
			input_cap_cache_ttl_ms: 14_400_000,
			dreamer: { model: "x" },
		};
		const warnings = stripUnsafeProjectConfigFields(raw);

		expect("input_cap" in raw).toBe(false);
		expect("input_cap_cache_ttl_ms" in raw).toBe(false);
		expect(warnings.join("\n")).toContain(
			"Ignoring input_cap from project config",
		);
		expect(warnings.join("\n")).toContain(
			"Ignoring input_cap_cache_ttl_ms from project config",
		);
	});
});
