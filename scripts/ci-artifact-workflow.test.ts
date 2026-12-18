import { expect, test } from "bun:test";
import { existsSync, readdirSync, readFileSync } from "node:fs";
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
type Job = {
    name?: string;
    needs?: string | string[];
    steps?: Step[];
    strategy?: { matrix?: Record<string, unknown> };
};
type Workflow = { jobs: Record<string, Job> };
type Action = { inputs: Record<string, { default?: string }>; runs: { steps: Step[] } };

const waitAction = "./.github/actions/wait-ci-artifact";
const restoreDistsAction = "./.github/actions/restore-ci-dists";
const attemptSuffix = "-${{ github.run_attempt }}";

async function yaml<T>(path: string): Promise<T> {
    return Bun.YAML.parse(await Bun.file(new URL(`../.github/${path}`, import.meta.url)).text()) as T;
}

test("each CI artifact producer names the upload step that its waiter looks for", async () => {
    const ci = await yaml<Workflow>("workflows/ci.yml");
    const restore = await yaml<Action>("actions/restore-ci-dists/action.yml");
    const waiter = await yaml<Action>("actions/wait-ci-artifact/action.yml");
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

function artifactPairs(job: Job, name: string, artifact: string): string[] {
    // Expand the job name and artifact together so the Windows probes can
    // identify the default-mode archive without accepting another mode's name.
    const matrixRef = /\$\{\{\s*matrix\.([\w-]+)\s*\}\}/g;
    let pairs = [[name, artifact]];
    const axes = new Set([name, artifact].flatMap((template) => Array.from(template.matchAll(matrixRef), (match) => match[1]!)));
    for (const axis of axes) {
        const values = job.strategy?.matrix?.[axis];
        if (!Array.isArray(values) || !values.length || values.some((value) => !["string", "number", "boolean"].includes(typeof value))) {
            throw new Error(`Unsupported matrix axis ${axis} for ${name} / ${artifact}`);
        }
        pairs = pairs.flatMap((pair) => values.map((value) => pair.map((template) =>
            template.replace(matrixRef, (ref, key) => key === axis ? String(value) : ref),
        )));
    }
    return pairs.map((pair) => JSON.stringify(pair));
}

test("same-run artifact waits declare their producers in needs", async () => {
    const restore = await yaml<Action>("actions/restore-ci-dists/action.yml");
    const restoreWaits = restore.runs.steps.filter((step) => step.uses === waitAction);
    expect(restoreWaits.length).toBeGreaterThan(0);

    const errors: string[] = [];
    for (const workflow of readdirSync(new URL("../.github/workflows/", import.meta.url))) {
        if (!/\.ya?ml$/.test(workflow)) continue;
        const { jobs } = await yaml<Workflow>(`workflows/${workflow}`);
        const producers = Object.entries(jobs).map(([id, job]) => ({
            id,
            uploads: new Set((job.steps ?? []).flatMap((step) =>
                step.uses?.startsWith("actions/upload-artifact@") && step.with?.name?.endsWith(attemptSuffix)
                    ? artifactPairs(job, job.name ?? id, step.with.name)
                    : [],
            )),
        }));
        for (const [id, job] of Object.entries(jobs)) {
            const needs = typeof job.needs === "string" ? [job.needs] : job.needs ?? [];
            const waits = (job.steps ?? []).flatMap((step) => {
                if (step.uses === restoreDistsAction) return restoreWaits;
                return step.uses === waitAction ? [step] : [];
            });
            for (const wait of waits) {
                const { artifact, producer } = wait.with ?? {};
                if (!artifact || !producer) {
                    errors.push(`${workflow}:${id}: missing waiter artifact or producer input`);
                    continue;
                }
                const pairs = artifactPairs(job, producer, `${artifact}${attemptSuffix}`);
                const matching = producers.filter(({ uploads }) => pairs.every((pair) => uploads.has(pair)));
                const producerId = matching[0]?.id;
                if (matching.length !== 1 || !producerId) {
                    errors.push(`${workflow}:${id}: expected one producer named ${producer} for ${artifact}`);
                } else if (!needs.includes(producerId)) {
                    errors.push(`${workflow}:${id}: missing needs: ${producerId}`);
                }
            }
        }
    }
    if (errors.length) throw new Error(errors.join("\n"));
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

const installWorkspaceAction = "actions/install-workspace/action.yml";
const registryFailed = "${{ steps.registry.outputs.retry == 'true' }}";

test("Linux CI retains the exact Bun workspace cache key and only preflight opts in to saving", async () => {
    const ci = await yaml<Workflow>("workflows/ci.yml");
    const action = await yaml<Action>(installWorkspaceAction);
    const installs = Object.entries(ci.jobs).flatMap(([job, { steps = [] }]) => {
        expect(steps.some((step) => step.run?.startsWith("bash scripts/ci/install-workspace.sh"))).toBe(false);
        return steps
            .filter((step) => step.uses === "./.github/actions/install-workspace" && !step.with?.installer)
            .map((step) => ({ job, step }));
    });
    expect(installs).toHaveLength(16);
    expect(installs.filter(({ step }) => step.with?.["save-cache"] === "true").map(({ job }) => job)).toEqual([
        "preflight",
    ]);
    expect(action.inputs["save-cache"]?.default).toBe("false");
    const [, bun, restore] = action.runs.steps;
    expect(bun?.run).toContain("--cache-identity");
    expect(bun?.env?.LOCK_HASH).toBe("${{ hashFiles('bun.lock') }}");
    expect(bun?.run).toContain(
        `printf 'key=%s-%s-%s-%s\\n' "$CACHE_NAME" "$RUNNER_OS" "$RUNNER_ARCH" "$identity"`,
    );
    expect(restore?.uses).toBe("actions/cache/restore@v4");
    expect(restore?.["continue-on-error"]).toBe(true);
    expect(restore?.env?.SEGMENT_DOWNLOAD_TIMEOUT_MINS).toBe("2");
    expect(restore?.with).toEqual({
        path: "${{ runner.temp }}/${{ inputs.cache-name }}",
        key: "${{ steps.bun.outputs.key }}",
    });
});

test("only first-attempt preflight success checks and seeds an absent key without downloading", async () => {
    const { runs } = await yaml<Action>(installWorkspaceAction);
    const [, , restore, , lookup, promote, save] = runs.steps;
    expect(lookup?.uses).toBe("actions/cache/restore@v4");
    expect(lookup?.if).toBe(
        "${{ inputs.save-cache == 'true' && steps.registry.outputs.installed == 'true' && steps.bun.outcome == 'success' }}",
    );
    expect(lookup?.["continue-on-error"]).toBe(true);
    expect(lookup?.with).toEqual({ ...restore?.with, "lookup-only": "true" });
    expect(promote?.if).toBe("${{ steps.lookup.outcome == 'success' && steps.lookup.outputs.cache-hit != 'true' }}");
    expect(promote?.["continue-on-error"]).toBe(true);
    expect(save?.uses).toBe("actions/cache/save@v4");
    expect(save?.["continue-on-error"]).toBe(true);
    expect(save?.with).toEqual(restore?.with);
    expect(save?.if).toBe("${{ steps.promote.outcome == 'success' }}");

    await withWorkspaceWrapper(async ({ step, registryCache, restoredCache }) => {
        const result = step("registry", "success");
        expect(result).toMatchObject({ status: 0, outputs: "installed=true\n" });
        expect(step("promote", "success").status).toBe(0);
        expect(await Bun.file(join(restoredCache, "downloaded")).exists()).toBe(true);
        expect(await Bun.file(join(registryCache, "downloaded")).exists()).toBe(false);
    });
});

const stubWrapper = String.raw`set -eu
if [[ "$1" == --pause-after-first ]]; then
  reason_file=$2
  shift 2
  [[ "$*" == --frozen-lockfile ]]
  printf 'attempt 1: %s %s\n' "$BUN_INSTALL_CACHE_DIR" "$*"
  mkdir -p node_modules "$BUN_INSTALL_CACHE_DIR"
  touch node_modules/partial "$BUN_INSTALL_CACHE_DIR/downloaded"
  case "$STUB_MODE" in
    success) exit 0 ;;
    canceled) exit 143 ;;
    timeout) printf 'timeout after 120s\n' > "$reason_file"; exit 124 ;;
    lockfile)
      echo 'error: frozen lockfile differs' >&2
      printf 'exit code 17\n' > "$reason_file"
      exit 17 ;;
  esac
fi
first=1
if [[ "$1" == --resume-after-first ]]; then
  first=2
  shift
fi
[[ "$*" == --frozen-lockfile && -f node_modules/partial && -f "$BUN_INSTALL_CACHE_DIR/downloaded" ]]
for (( attempt=first; attempt<=3; attempt++ )); do
  printf 'attempt %s: %s %s\n' "$attempt" "$BUN_INSTALL_CACHE_DIR" "$*"
  [[ "$STUB_MODE" == lockfile ]] || exit 0
  echo 'error: frozen lockfile differs' >&2
done
echo 'retry-install: workspace dependencies failed after 3 attempts (exit code 17)' >&2
exit 17
`;

type StubMode = "success" | "lockfile" | "timeout" | "canceled";
type StepResult = { status: number | null; stdout: string; stderr: string; outputs: string };

async function withWorkspaceWrapper(
    testSteps: (fixture: {
        step: (id: string, mode: StubMode, env?: Record<string, string>) => StepResult;
        registryCache: string;
        restoredCache: string;
    }) => Promise<void>,
) {
    const action = await yaml<Action>(installWorkspaceAction);
    const cwd = await mkdtemp(join(tmpdir(), "ci-bun-package-cache-"));
    try {
        await mkdir(join(cwd, "scripts/ci"), { recursive: true });
        await Bun.write(join(cwd, "scripts/ci/install-workspace.sh"), stubWrapper);
        await Bun.write(
            join(cwd, "scripts/ci/run-ci-install.sh"),
            Bun.file(new URL("ci/run-ci-install.sh", import.meta.url)),
        );
        const registryCache = join(cwd, "bun-workspace-packages-registry");
        const restoredCache = join(cwd, "bun-workspace-packages");
        const step = (id: string, mode: StubMode, env?: Record<string, string>): StepResult => {
            const stepDef = action.runs.steps.find((candidate) => candidate.id === id)!;
            const run = stepDef.run!;
            const output = join(cwd, `${id}-outputs`);
            const result = Bun.spawnSync(["bash", "-e", "-c", run], {
                cwd,
                timeout: 10_000,
                env: {
                    ...process.env,
                    ...Object.fromEntries(
                        Object.entries(stepDef.env ?? {}).map(([key, value]) => [
                            key,
                            value.replace("${{ runner.temp }}", cwd).replace(/\$\{\{ inputs\.([\w-]+) \}\}/g,
                                (_, input) => action.inputs[input]?.default ?? ""),
                        ]),
                    ),
                    RUNNER_TEMP: cwd,
                    GITHUB_OUTPUT: output,
                    STUB_MODE: mode,
                    ...env,
                },
            });
            return {
                status: result.exitCode,
                stdout: result.stdout.toString(),
                stderr: result.stderr.toString(),
                outputs: existsSync(output) ? readFileSync(output, "utf8") : "",
            };
        };
        await testSteps({ step, registryCache, restoredCache });
    } finally {
        await rm(cwd, { force: true, recursive: true });
    }
}

test("healthy Linux workspace installs never restore package data", async () => {
    const { runs } = await yaml<Action>(installWorkspaceAction);
    const [registry, bun, restore, retry] = runs.steps;
    expect(registry?.if).toBeUndefined();
    expect(registry?.["continue-on-error"]).toBeUndefined();
    expect(bun?.if).toBe(
        "${{ steps.registry.outputs.retry == 'true' || (inputs.save-cache == 'true' && steps.registry.outputs.installed == 'true') }}",
    );
    expect(bun?.["continue-on-error"]).toBe(true);
    expect(restore?.if).toBe("${{ steps.registry.outputs.retry == 'true' && steps.bun.outcome == 'success' }}");
    expect(retry?.if).toBe(registryFailed);

    await withWorkspaceWrapper(async ({ step, registryCache }) => {
        const result = step("registry", "success");
        expect(result).toEqual({
            status: 0,
            stdout: `attempt 1: ${registryCache} --frozen-lockfile\nworkspace install: registry install succeeded on the first attempt.\n`,
            stderr: "",
            outputs: "installed=true\n",
        });
    });
});

test("workspace cache fallback uses exactly the two remaining frozen attempts", async () => {
    await withWorkspaceWrapper(async ({ step, registryCache, restoredCache }) => {
        const first = step("registry", "lockfile");
        expect(first).toEqual({
            status: 0,
            stdout: `attempt 1: ${registryCache} --frozen-lockfile\nworkspace install: attempt 1/3 failed (exit code 17); restoring packages.\n`,
            stderr: "error: frozen lockfile differs\n",
            outputs: "retry=true\n",
        });
        await mkdir(restoredCache);
        await Bun.write(join(restoredCache, "downloaded"), "cached packages");
        const second = step("retry", "lockfile", { CACHE_HIT: "true", RESTORE_OUTCOME: "success" });
        expect(second.status).toBe(17);
        expect(second.stdout.trimEnd().split("\n")).toEqual([
            "Package cache: exact hit; installing from restored packages.",
            `attempt 2: ${restoredCache} --frozen-lockfile`,
            `attempt 3: ${restoredCache} --frozen-lockfile`,
        ]);
        expect(second.stderr.trimEnd().split("\n")).toEqual([
            "error: frozen lockfile differs",
            "error: frozen lockfile differs",
            "retry-install: workspace dependencies failed after 3 attempts (exit code 17)",
        ]);
    });
});

test.each([
    ["miss", "", "success", false, "no entry"],
    ["failed", "", "failure", false, "restore failed"],
    ["without a key", "", "skipped", false, "cache key unavailable"],
    ["partial", "", "success", true, "restore left files without a usable exact hit"],
    ["failed with partial data", "true", "failure", true, "restore left files without a usable exact hit"],
] as const)("workspace cache %s falls back to the first attempt's registry cache", async (_, hit, outcome, hasFiles, message) => {
    await withWorkspaceWrapper(async ({ step, registryCache, restoredCache }) => {
        const first = step("registry", "timeout");
        expect(first).toMatchObject({ status: 0, outputs: "retry=true\n" });
        expect(first.stdout).toContain("attempt 1/3 failed (timeout after 120s); restoring packages.");
        if (hasFiles) await mkdir(restoredCache);
        const second = step("retry", "success", { CACHE_HIT: hit, RESTORE_OUTCOME: outcome });
        expect(second.status).toBe(0);
        expect(second.stdout.trimEnd().split("\n")).toEqual([
            `Package cache: ${message}; retrying the registry.`,
            `attempt 2: ${registryCache} --frozen-lockfile`,
        ]);
    });
});

test("a canceled workspace wrapper does not authorize retries", async () => {
    await withWorkspaceWrapper(async ({ step }) => {
        const result = step("registry", "canceled");
        expect(result).toMatchObject({ status: 143, outputs: "" });
        expect(result.stdout).not.toContain("restoring packages");
    });
});
