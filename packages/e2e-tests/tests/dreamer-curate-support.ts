import { expect } from "bun:test";
import { readFileSync, writeFileSync } from "node:fs";
import type { CapturedRequest } from "../src/mock-provider/server";
import { providerSystemText } from "../src/provider-system-text";
import { CANONICAL_DREAM_TASKS } from "../../plugin/src/features/magic-context/dreamer/task-registry";

export const PRIMARY_MARKER = "CURATE_PRIMARY_FIXTURE: tell me what this project does.";
export const CURATE_TOOL = "ctx_memory_curate";
export const CATEGORY = "ARCHITECTURE";

export const curateOnly = {
    tasks: Object.fromEntries(
        CANONICAL_DREAM_TASKS.map((task) => [
            task,
            { schedule: task === "curate" ? "0 3 * * 0" : "" },
        ]),
    ),
};

export function isCurateRequest(body: Record<string, unknown>): boolean {
    return providerSystemText(body).includes(
        "You are a memory-pool curator for the magic-context system.",
    );
}

interface ToolSpec {
    name: string;
    input_schema?: { properties?: Record<string, unknown>; required?: string[] };
    parameters?: ToolSpec["input_schema"];
}

function toolsOf(body: Record<string, unknown>): ToolSpec[] {
    return Array.isArray(body.tools) ? body.tools : [];
}

export function successorSchema(body: Record<string, unknown>) {
    const alias = toolsOf(body).find(({ name }) => name === CURATE_TOOL);
    return alias?.input_schema ?? alias?.parameters;
}

export function assertCurateTools(requests: readonly CapturedRequest[]): void {
    const child = requests.find(({ body }) => isCurateRequest(body));
    expect(child).toBeDefined();
    const body = child!.body;
    expect(
        toolsOf(body)
            .map(({ name }) => name)
            .filter((name) => name.startsWith("ctx_"))
            .sort(),
    ).toEqual(["ctx_memory", CURATE_TOOL]);
    const schema = successorSchema(body);
    expect(schema?.properties?.superseded_by).toMatchObject({ type: "number" });
    expect(schema?.required).not.toContain("superseded_by");
}

export function capturePrimaryTools(
    requests: readonly CapturedRequest[],
    expectList = false,
): void {
    const primary = requests.find(
        ({ body, rawBody }) =>
            rawBody?.includes(PRIMARY_MARKER) &&
            toolsOf(body).some(({ name }) => name === "ctx_memory"),
    );
    expect(primary).toBeDefined();
    const tools = toolsOf(primary!.body);
    expect(tools.map(({ name }) => name)).not.toContain(CURATE_TOOL);
    expect(tools.some(({ name }) => name === "ctx_memory_list")).toBe(expectList);
    const bytes = JSON.stringify(tools);
    const capturePath = process.env.MC_E2E_CURATE_PRIMARY_OUT;
    if (capturePath) writeFileSync(capturePath, bytes);
    const basePath = process.env.MC_E2E_CURATE_PRIMARY_BASE;
    if (basePath) expect(bytes).toBe(readFileSync(basePath, "utf8"));
}

export function captureChildTools(requests: readonly CapturedRequest[]): void {
    const capturePath = process.env.MC_E2E_CURATE_CHILD_OUT;
    const child = requests.find(({ body }) => isCurateRequest(body));
    if (capturePath && child) writeFileSync(capturePath, JSON.stringify(toolsOf(child.body)));
}
