import { expect, test } from "bun:test";
import { readdirSync } from "node:fs";
import { mkdir, mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

type Step = {
    name?: string;
    id?: string;
    uses?: string;
    with?: Record<string, string>;
    run?: string;
    if?: string;
    env?: Record<string, string>;
    "continue-on-error"?: boolean;
};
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

test("Linux CI restores exact Bun workspace packages and only preflight saves", async () => {
    const ci = await yaml<Workflow>("workflows/ci.yml");
    const action = await yaml<Action>("actions/install-workspace/action.yml");
    const installs = Object.entries(ci.jobs).flatMap(([job, { steps = [] }]) => {
        expect(steps.some((step) => step.run?.startsWith("bash scripts/ci/install-workspace.sh"))).toBe(false);
        return steps
            .filter((step) => step.uses === "./.github/actions/install-workspace")
            .map((step) => ({ job, step }));
    });
    expect(installs).toHaveLength(21);
    expect(installs.filter(({ step }) => step.with?.["save-cache"] === "true").map(({ job }) => job)).toEqual([
        "preflight",
    ]);
    expect(action.inputs["save-cache"]?.default).toBe("false");
    const [bun, restore, install, save] = action.runs.steps;
    expect(bun?.run).toContain("$(bun --version)");
    expect(restore?.uses).toBe("actions/cache/restore@v4");
    expect(restore?.["continue-on-error"]).toBe(true);
    expect(restore?.env?.SEGMENT_DOWNLOAD_TIMEOUT_MINS).toBe("2");
    expect(restore?.with?.key).toBe(
        "bun-workspace-packages-${{ runner.os }}-${{ runner.arch }}-${{ steps.bun.outputs.version }}-${{ hashFiles('bun.lock') }}",
    );
    expect(restore?.with).not.toHaveProperty("restore-keys");
    expect(install?.if).toBeUndefined();
    expect(install?.env?.BUN_INSTALL_CACHE_DIR).toBe(restore?.with?.path);
    expect(save?.uses).toBe("actions/cache/save@v4");
    expect(save?.["continue-on-error"]).toBe(true);
    expect(save?.with).toEqual({
        path: restore?.with?.path,
        key: "${{ steps.restore.outputs.cache-primary-key }}",
    });
    expect(save?.if).toBe(
        "${{ inputs.save-cache == 'true' && steps.restore.outputs.cache-hit != 'true' && steps.install.outputs.saveable == 'true' && steps.install.outcome == 'success' }}",
    );
});

test("workspace install falls through failed restores and never bypasses the frozen wrapper", async () => {
    const action = await yaml<Action>("actions/install-workspace/action.yml");
    const run = action.runs.steps.find((step) => step.id === "install")!.run!;
    const cwd = await mkdtemp(join(tmpdir(), "ci-bun-package-cache-"));
    try {
        await mkdir(join(cwd, "scripts/ci"), { recursive: true });
        await Bun.write(join(cwd, "scripts/ci/install-workspace.sh"), `printf '%s\n' "wrapper $BUN_INSTALL_CACHE_DIR $*"
exit "$STUB_STATUS"
`);
        for (const [phase, hit, outcome, hasFiles, status, message] of [
            ["miss", "", "success", false, 0, "no exact hit"],
            ["failed", "", "failure", false, 0, "restore failed"],
            ["partial", "", "success", true, 0, "restore left files without an exact hit"],
            ["hit", "true", "success", true, 17, "exact hit; running the frozen install"],
        ] as const) {
            const temp = join(cwd, phase);
            const cache = join(temp, "bun-workspace-packages");
            const output = join(temp, "outputs");
            await mkdir(hasFiles ? cache : temp, { recursive: true });
            await Bun.write(output, "");
            const result = Bun.spawnSync(["bash", "-e", "-c", run], {
                cwd,
                timeout: 10_000,
                env: {
                    ...process.env,
                    RUNNER_TEMP: temp,
                    BUN_INSTALL_CACHE_DIR: cache,
                    CACHE_HIT: hit,
                    RESTORE_OUTCOME: outcome,
                    GITHUB_OUTPUT: output,
                    STUB_STATUS: String(status),
                },
            });
            expect(result.exitCode, result.stderr.toString()).toBe(status);
            const stdout = result.stdout.toString();
            expect(stdout).toContain(`Bun package cache: ${message}`);
            const expectedCache = phase === "partial" ? join(temp, "bun-workspace-packages-fallback") : cache;
            expect(stdout.trimEnd().split("\n").slice(1)).toEqual([
                `wrapper ${expectedCache} --frozen-lockfile`,
            ]);
            expect(await Bun.file(output).text()).toBe(phase === "miss" ? "saveable=true\n" : "");
        }
    } finally {
        await rm(cwd, { force: true, recursive: true });
    }
});
