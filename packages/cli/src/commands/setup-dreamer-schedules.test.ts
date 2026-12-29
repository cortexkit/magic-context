import { afterEach, expect, it } from "bun:test";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DreamerConfigSchema } from "@magic-context/core/config/schema/magic-context";
import {
    resolveDreamerTaskModel,
    resolveHistorianModel,
} from "@magic-context/core/shared/model-resolution";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import { writeMagicContextConfig as writeOpenCode } from "./setup-opencode";
import { writeMagicContextConfig as writePi } from "./setup-pi";

const roots: string[] = [];
afterEach(() => {
    for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

function editSchedules(host: "opencode" | "pi", config: unknown) {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-schedule-setup-"));
    roots.push(root);
    const path = join(root, "magic-context.jsonc");
    writeFileSync(path, JSON.stringify(config));
    const choices = {
        historianModel: "test/historian",
        dreamerEnabled: true,
        dreamerModel: "test/dreamer",
        dreamerTasks: {
            verify: { schedule: "0 3 * * *" },
            "review-user-memories": { schedule: "" },
        },
    };
    if (host === "opencode") writeOpenCode(path, { ...choices, claudeMax: false });
    else writePi(path, { ...choices, embedding: { provider: "local", model: "test-embedding" } });
    return JSON.parse(readFileSync(path, "utf-8"));
}

it.each([
    "opencode",
    "pi",
] as const)("keeps existing task settings when editing schedules in %s setup", (host) => {
    const result = editSchedules(host, {
        dreamer: {
            tasks: {
                verify: { schedule: "0 2 * * *", token_budget: 100_000 },
                "review-user-memories": { schedule: "0 2 * * *", promotion_threshold: 7 },
                retrospective: { schedule: "0 2 * * *", recency_days: 5 },
            },
            [host]: { tasks: { verify: { model: "test/verify", timeout_minutes: 8 } } },
        },
    });
    const tasks = DreamerConfigSchema.parse(result.dreamer).tasks;
    expect(tasks.verify).toEqual({ schedule: "0 3 * * *", token_budget: 100_000 });
    expect(tasks["review-user-memories"]).toEqual({ schedule: "", promotion_threshold: 7 });
    expect(tasks.retrospective).toEqual({ schedule: "0 2 * * *", recency_days: 5 });
    expect(
        resolveDreamerTaskModel({ config: result, harness: host, task: "verify" }),
    ).toMatchObject({
        primary: { model: "test/verify" },
        timeoutMinutes: 8,
    });
});

it.each([
    "opencode",
    "pi",
] as const)("keeps task settings from legacy scheduling config in %s setup", (host) => {
    const result = editSchedules(host, {
        dreamer: { schedule: "02:00-03:00", tasks: ["verify"], task_timeout_minutes: 12 },
        experimental: { user_memories: { enabled: true, promotion_threshold: 7 } },
    });
    const tasks = DreamerConfigSchema.parse(result.dreamer).tasks;
    expect(tasks.verify.schedule).toBe("0 3 * * *");
    expect(tasks.curate.schedule).toBe("");
    expect(tasks["review-user-memories"]).toEqual({ schedule: "", promotion_threshold: 7 });
    expect(
        resolveDreamerTaskModel({ config: result, harness: host, task: "verify" }).timeoutMinutes,
    ).toBe(12);
    expect(result.experimental?.user_memories).toBeUndefined();
});

it("lets a task's own timeout and other experimental settings stay when it converts an old file", () => {
    const result = editSchedules("pi", {
        dreamer: {
            schedule: "02:00-03:00",
            tasks: ["verify"],
            task_timeout_minutes: 12,
            pi: { tasks: { verify: { timeout_minutes: 8 } } },
        },
        experimental: {
            user_memories: { enabled: true, promotion_threshold: 7 },
            temporal_awareness: true,
        },
    });
    const minutes = (harness: "opencode" | "pi" | "omp") =>
        resolveDreamerTaskModel({ config: result, harness, task: "verify" }).timeoutMinutes;
    expect(minutes("pi")).toBe(8);
    expect(minutes("opencode")).toBe(12);
    // Oh My Pi goes on inheriting Pi's settings: a block of its own would end that.
    expect(result.dreamer.omp).toBeUndefined();
    expect(minutes("omp")).toBe(8);
    expect(result.experimental).toEqual({ temporal_awareness: true });
});

it("writes a chosen thinking level for Oh My Pi and leaves Pi's alone", () => {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-thinking-"));
    roots.push(root);
    const path = join(root, "magic-context.jsonc");
    writeFileSync(
        path,
        JSON.stringify({ historian: { pi: { model: "test/pi", thinking_level: "high" } } }),
    );
    writePi(path, {
        historianModel: "test/omp",
        historianThinkingLevel: "low",
        dreamerEnabled: true,
        dreamerModel: null,
        embedding: { provider: "local", model: "test-embedding" },
        modelConfigHarness: "omp",
    });
    const config = JSON.parse(readFileSync(path, "utf-8"));
    expect(resolveHistorianModel(config, "omp").primary).toMatchObject({
        model: "test/omp",
        qualifier: "low",
    });
    expect(resolveHistorianModel(config, "pi").primary).toMatchObject({
        model: "test/pi",
        qualifier: "high",
    });
});
