import { expect, test } from "bun:test";
import { readdirSync } from "node:fs";

type Step = { name?: string; uses?: string; with?: Record<string, string>; run?: string };
type Workflow = { jobs: Record<string, { name?: string; steps?: Step[] }> };
type Action = { inputs: Record<string, { default?: string }>; runs: { steps: Step[] } };

async function yaml<T>(path: string): Promise<T> {
    return Bun.YAML.parse(await Bun.file(new URL(`../.github/${path}`, import.meta.url)).text()) as T;
}

test("each CI artifact producer names the upload step that its waiter looks for", async () => {
    const ci = await yaml<Workflow>("workflows/ci.yml");
    const restore = await yaml<Action>("actions/restore-ci-dists/action.yml");
    const waiter = await yaml<Action>("actions/wait-ci-artifact/action.yml");
    const waitAction = "./.github/actions/wait-ci-artifact";
    const consumers = [...restore.runs.steps, ...Object.values(ci.jobs).flatMap((job) => job.steps ?? [])].filter(
        (step) => step.uses === waitAction,
    );
    expect(consumers.length).toBeGreaterThan(0);
    for (const step of consumers) {
        const producer = Object.values(ci.jobs).find((job) => job.name === step.with?.producer);
        const upload = step.with?.["upload-step"] ?? waiter.inputs["upload-step"]?.default;
        expect(upload, `${step.with?.producer} upload-step input`).toBeTruthy();
        expect(producer?.steps?.find((candidate) => candidate.name === upload)?.uses, step.with?.producer).toBe(
            "actions/upload-artifact@v4",
        );
    }
    expect(waiter.runs.steps[0]?.run).toContain('--upload-step "$WAIT_UPLOAD_STEP"');
});

test("every workflow uses the one exact Bun version for all setup attempts", async () => {
    const action = await yaml<Action>("actions/setup-bun/action.yml");
    const installs = action.runs.steps.filter((step) => step.uses === "oven-sh/setup-bun@v2");
    expect(action.inputs["bun-version"]?.default).toMatch(/^\d+\.\d+\.\d+$/);
    expect(installs.map((step) => step.with?.["bun-version"])).toEqual(
        Array(3).fill("${{ inputs.bun-version }}"),
    );
    expect(action.runs.steps.at(-1)?.run).toBe("bun --version");
    for (const workflow of readdirSync(new URL("../.github/workflows/", import.meta.url))) {
        if (!/\.ya?ml$/.test(workflow)) continue;
        const { jobs } = await yaml<Workflow>(`workflows/${workflow}`);
        for (const job of Object.values(jobs)) {
            for (const step of job.steps ?? []) {
                expect(step.uses ?? "", workflow).not.toMatch(/^oven-sh\/setup-bun@/);
                if (step.uses === "./.github/actions/setup-bun") {
                    expect(step.with?.["bun-version"], workflow).toBeUndefined();
                }
            }
        }
    }
});
