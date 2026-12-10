import { expect, test } from "bun:test";
import { mkdir, mkdtemp, readlink, rm } from "node:fs/promises";
import { createServer, type Socket } from "node:net";
import { join, resolve } from "node:path";
import openCode2Versions from "../packages/e2e-tests/opencode2-versions.json";
import {
    area,
    budgetedCommand,
    ciOnlyJobs,
    condition,
    cpuBudget,
    dependencies,
    dependencyState,
    expand,
    githubOnly,
    JobBudget,
    laneDependencies,
    lanes,
    localRunCommand,
    localStepCommand,
    preflightGroups,
    resources,
    serializeTasks,
    shouldRunStep,
    workflowTimeoutMs,
    writesWorkspace,
} from "./gate";

const root = resolve(import.meta.dir, "..");
const workflow = Bun.YAML.parse(await Bun.file(join(root, ".github/workflows/ci.yml")).text()) as {
    jobs: Parameters<typeof lanes>[0];
};

test("full gate fits an eight-core slot by default and uses sixteen only explicitly", () => {
    expect(cpuBudget()).toBe(8);
    expect(cpuBudget("4")).toBe(4);
    expect(cpuBudget("16")).toBe(16);
    for (const value of ["1", "17", "NaN", "3.5"])
        expect(() => cpuBudget(value)).toThrow("GATE_CPUS");
});

test("shared workspace installs and package wrappers serialize without blocking after a rejection", async () => {
    const serial = serializeTasks();
    const gates = Array.from({ length: 4 }, () => Promise.withResolvers<void>());
    const exitsAtStart: number[][] = [];
    const exits: number[] = [];
    const results = gates.map((gate, index) =>
        serial(async () => {
            exitsAtStart.push([...exits]);
            await gate.promise;
            exits.push(index);
            return index;
        }),
    );
    for (const [index, gate] of gates.entries()) {
        await Promise.resolve();
        gate.resolve();
        await results[index];
    }
    expect(await Promise.all(results)).toEqual([0, 1, 2, 3]);
    expect(exitsAtStart).toEqual([[], [0], [0, 1], [0, 1, 2]]);
    await expect(
        serial(async () => {
            throw new Error("install failed");
        }),
    ).rejects.toThrow("install failed");
    expect(await serial(async () => "next install ran")).toBe("next install ran");
    expect(writesWorkspace("bun install --frozen-lockfile\n", "e2e-host-opencode")).toBe(true);
    expect(
        writesWorkspace(
            "bash scripts/ci/install-workspace.sh --frozen-lockfile",
            "e2e-host-opencode",
        ),
    ).toBe(true);
    expect(writesWorkspace("bash scripts/ci/unit.sh", "unit-plugin")).toBe(true);
    expect(writesWorkspace("bash scripts/ci/slow.sh", "slow-unit")).toBe(true);
    expect(writesWorkspace("bun install --cwd target/private-host", "e2e-host-opencode2")).toBe(
        false,
    );
    expect(writesWorkspace("cargo test", "rust-workspace-crates")).toBe(false);
});

test("local full expands CI's matrices, including both slow modes and every Rust shard", () => {
    const full = lanes(workflow.jobs);
    expect(full.filter((lane) => lane.id === "unit-plugin")).toHaveLength(8);
    expect(full.filter((lane) => lane.id === "unit-pi-plugin")).toHaveLength(8);
    expect(full.filter((lane) => lane.id === "slow-unit").map((lane) => lane.matrix.mode)).toEqual([
        "normal",
        "assertions",
    ]);
    for (const id of ["e2e-rust-hermetic", "e2e-rust-hermetic-build", "rust-mc-module-parity"])
        expect(full.some((lane) => lane.id === id)).toBe(false);
    expect(
        full.filter((lane) => lane.id === "rust-mc-module-lib").map((lane) => lane.matrix.shard),
    ).toEqual([1, 2, 3, 4]);
    const opencode2 = full.filter((lane) => lane.id === "e2e-host-opencode2");
    expect(opencode2.map((lane) => [lane.matrix.shard, lane.matrix.version])).toEqual(
        [0, 1, 2].flatMap((shard) =>
            openCode2Versions.compatibility.map((version) => [shard, version]),
        ),
    );
    expect(
        opencode2
            .filter((lane) => lane.matrix.version === "2.4.6")
            .map((lane) => lane.matrix.shard),
    ).toEqual([0, 1, 2]);
    expect(full.some((lane) => lane.id === "rust-raw-replay-review")).toBe(false);
    expect(full.filter((lane) => lane.id === "rust-dashboard")).toHaveLength(1);
    for (const id of ["unit-plugin", "unit-pi-plugin", "rust-mc-module-integration"])
        expect(workflow.jobs[id].steps.some((step) => step.uses?.includes("oracle"))).toBe(false);
    expect(full.filter((lane) => lane.id === "e2e-host-omp").map((lane) => lane.key)).toEqual([
        "e2e-host-omp-18.2.6",
        "e2e-host-omp-19.4.3",
    ]);
});

test("the zero-window harness-switch step follows the normal run in one Linux lib lane", () => {
    const job = workflow.jobs["rust-mc-module-lib"]!;
    const normal = job.steps.findIndex(
        (step) => step.name === "Check every selected test executed",
    );
    const zero = job.steps.findIndex(
        (step) => step.name === "Run harness-switch tests with a zero reply window",
    );
    expect(normal).toBeGreaterThan(-1);
    expect(zero).toBeGreaterThan(normal);
    const step = job.steps[zero]!;
    expect(step.run).toBe("bash scripts/ci/rust-mc-module-lib-run-harness-switch-zero-window.sh");
    expect(
        lanes(workflow.jobs)
            .filter((lane) => lane.job === job && shouldRunStep(step, lane.matrix, false, false))
            .map((lane) => lane.key),
    ).toEqual(["rust-mc-module-lib-1"]);
});

test("matrix substitutions and once-only checks fail closed on unknown workflow syntax", () => {
    expect(expand('bash shard.sh "${{ matrix.shard }}"', { shard: 3 })).toBe('bash shard.sh "3"');
    expect(() => expand("${{ matrix.missing }}", {})).toThrow("Unsupported");
    expect(condition(undefined, {}, true)).toBe(false);
    expect(condition("${{ !cancelled() }}", {}, true)).toBe(true);
    expect(
        condition(
            "${{ !cancelled() && matrix.shard == 0 && steps.dists.outcome == 'success' }}",
            { shard: 0 },
            true,
            true,
        ),
    ).toBe(true);
    expect(condition("${{ !cancelled() && matrix.shard == 0 }}", { shard: 1 }, false)).toBe(false);
    expect(() => condition("${{ success() }}", {}, false)).toThrow("Unsupported");
    // Local runs are never the scheduled drift run; a failure still skips the step.
    expect(condition("${{ github.event_name != 'schedule' }}", {}, false)).toBe(true);
    expect(condition("${{ github.event_name == 'schedule' }}", {}, false)).toBe(false);
    expect(condition("${{ github.event_name != 'schedule' }}", {}, true)).toBe(false);
    expect(() => condition("${{ github.event_name != 'push' }}", {}, false)).toThrow("Unsupported");
    expect(
        condition("${{ !cancelled() && steps.dists.outcome == 'success' }}", {}, false, false),
    ).toBe(false);
    expect(
        condition("${{ !cancelled() && steps.dists.outcome == 'success' }}", {}, true, true),
    ).toBe(true);
});

test("GitHub-only failure upload does not block the rest of a passing local lane", () => {
    const steps = [
        { run: "bash test-shard.sh" },
        { uses: "actions/upload-artifact@v4", if: "${{ failure() }}" },
        { run: "bash check-results.sh" },
    ];
    expect(steps.filter((step) => shouldRunStep(step, {}, false, false))).toEqual([
        steps[0],
        steps[2],
    ]);
});

test("failure condition is still refused on local run and dist restore steps", () => {
    const condition = "${{ failure() }}";
    for (const step of [{ run: "bash check.sh" }, { uses: "./.github/actions/restore-ci-dists" }]) {
        expect(() => shouldRunStep({ ...step, if: condition }, {}, false, false)).toThrow(
            `Unsupported local step condition: ${condition}`,
        );
    }
});

test("dashboard archive cache actions are skipped without dropping the local install", () => {
    const steps = workflow.jobs["rust-dashboard"]!.steps;
    const cache = steps.filter((step) => step.uses?.startsWith("actions/cache/"));
    expect(cache.map((step) => step.uses)).toEqual([
        "actions/cache/restore@v4",
        "actions/cache/save@v4",
    ]);
    for (const failed of [false, true]) {
        expect(cache.every((step) => !shouldRunStep(step, {}, failed, false))).toBe(true);
    }
    const install = steps.find((step) => step.name === "Install dashboard Linux dependencies")!;
    expect(shouldRunStep(install, {}, false, false)).toBe(true);
});

test("preflight maps the GitHub workspace cache action to the real frozen install", () => {
    const install = workflow.jobs.preflight!.steps.find(
        (step) => step.name === "Install dependencies",
    )!;
    expect(install.uses).toBe("./.github/actions/install-workspace");
    expect(shouldRunStep(install, {}, false, false)).toBe(true);
    expect(shouldRunStep(install, {}, true, false)).toBe(false);
    const command = localRunCommand(install)!;
    expect(command).toBe("bash scripts/ci/install-workspace.sh --frozen-lockfile");
    expect(writesWorkspace(command, "preflight")).toBe(true);
});

test("every non-transport CI check is runnable locally and shared scripts have no Actions expressions", async () => {
    const files = new Set<string>();
    for (const lane of lanes(workflow.jobs)) {
        for (const step of lane.job.steps) {
            const command = localRunCommand(step);
            if (!command || githubOnly.has(step.name ?? "")) continue;
            expand(command, lane.matrix, root, "target/test-temp");
            const match = command.match(/^bash (scripts\/ci\/[\w-]+\.sh)/);
            if (match) files.add(match[1]!);
            else if (command.trim() !== "bun install --frozen-lockfile")
                expect([
                    "Reject tracked ignored CortexKit files",
                    "Reject internal documentation in docs",
                    "Exercise planted layout violations",
                    "Verify archive provenance",
                    "Restore executable and auxiliary binaries",
                    "Restore staged native driver",
                    "Fetch pinned master baseline",
                    "Fetch pinned standalone differential base",
                    "Test module wire protocol with daemon and mock runner",
                ]).toContain(step.name ?? command);
        }
    }
    expect(files.size).toBeGreaterThan(35);
    for (const path of files) expect(await Bun.file(join(root, path)).text()).not.toContain("${{");
});

test("local producer dependencies and writable output locks preserve the CI handoffs", () => {
    expect(dependencies("rust-mc-module-lib")).toEqual(["rust-lib-archive"]);
    expect(dependencies("rust-mc-module-integration")).toEqual([]);
    expect(resources("rust-mc-module-lib").lock).toBe("nextest-junit");
    expect(resources("rust-lib-archive").lock).toBe(resources("rust-clippy").lock);
});

test("local standalone baselines use private Git objects without changing the CI command", () => {
    const fetch = workflow.jobs["unit-plugin"].steps.find(
        (step) => step.name === "Fetch pinned standalone differential base",
    );
    expect(fetch).toBeDefined();
    expect(localStepCommand(fetch?.name, fetch?.run ?? "")).toBe(
        "GATE_BASELINE_PIN=.github/standalone-differential-base bash scripts/ci/rust-raw-replay-review-fetch-pinned-master-baseline.sh",
    );
    expect(localStepCommand("Other step", "echo unchanged")).toBe("echo unchanged");
    expect(() => localStepCommand(fetch?.name, "git fetch changed")).toThrow("Unsupported");
});

test("local dashboard Rust tests use a writable copy without changing the CI command", () => {
    const command = "bash scripts/ci/rust-dashboard-test.sh";
    expect(localStepCommand("Test dashboard Rust backend", command)).toBe(
        `GATE_DASHBOARD_WRITABLE_COPY=1 ${command}`,
    );
});

test("workflow job timeouts are shared across commands instead of resetting per step", () => {
    expect(workflowTimeoutMs({ name: "default", steps: [] })).toBe(360 * 60_000);
    expect(workflowTimeoutMs({ name: "CI cap", steps: [], "timeout-minutes": 10 })).toBe(600_000);
    for (const minutes of [0, -1, 1.5, 361])
        expect(() =>
            workflowTimeoutMs({ name: "invalid", steps: [], "timeout-minutes": minutes }),
        ).toThrow("timeout-minutes");
    let time = 0;
    const budget = new JobBudget(1000, () => time);
    expect(budgetedCommand("first", budget)[2]).toBe("1.000s");
    time = 700;
    expect(budgetedCommand("second", budget)[2]).toBe("0.300s");
    time = 999.9;
    expect(budgetedCommand("last fraction", budget)[2]).toBe("0.001s");
    time = 1000;
    expect(budget.expired()).toBe(true);
    expect(() => budgetedCommand("must not start", budget)).toThrow("budget exhausted");
});

test("unknown job-level conditions and uninterpretable needs fail before execution", () => {
    expect(() =>
        lanes({
            surprise: { name: "surprise", if: "${{ github.event_name == 'push' }}", steps: [] },
        }),
    ).toThrow("Unsupported local job condition");
    expect(() =>
        lanes({ surprise: { name: "surprise", needs: "${{ inputs.producer }}", steps: [] } }),
    ).toThrow("Unsupported local job needs");
    expect(() => lanes({ surprise: { name: "surprise", needs: ["missing"], steps: [] } })).toThrow(
        "Unknown job dependency",
    );
    const jobs = lanes({
        producer: { name: "producer", steps: [] },
        consumer: { name: "consumer", needs: "producer", steps: [] },
    });
    const consumer = jobs.find((lane) => lane.id === "consumer")!;
    expect(laneDependencies(consumer)).toEqual(["producer"]);
    expect(dependencyState(consumer, jobs, new Map(), false)).toBe("wait");
    expect(dependencyState(consumer, jobs, new Map([["producer", false]]), false)).toBe("blocked");
    expect(dependencyState(consumer, jobs, new Map([["producer", true]]), false)).toBe("ready");
});

test("failed dist production cannot feed consumers, while unrelated static failures do not suppress good dists", async () => {
    const jobs = lanes({
        preflight: { name: "preflight", steps: [] },
        consumer: { name: "consumer", steps: [{ uses: "./.github/actions/restore-ci-dists" }] },
        docs: { name: "docs", needs: ["preflight"], steps: [] },
    });
    const consumer = jobs.find((lane) => lane.id === "consumer")!;
    const docs = jobs.find((lane) => lane.id === "docs")!;
    const staticsFailed = new Map([["preflight", false]]);
    expect(dependencyState(consumer, jobs, staticsFailed, false)).toBe("blocked");
    expect(dependencyState(consumer, jobs, staticsFailed, true)).toBe("ready");
    expect(dependencyState(docs, jobs, staticsFailed, true)).toBe("blocked");
    const outcome = await preflightGroups(
        workflow.jobs.preflight!.steps,
        async (_steps, label) => label !== "dists",
    );
    expect(outcome).toEqual({ ok: false, distsReady: false });
    const staticFailure = await preflightGroups(
        workflow.jobs.preflight!.steps,
        async (_steps, label) => !label.startsWith("independent"),
    );
    expect(staticFailure).toEqual({ ok: false, distsReady: true });
});

test("preflight overlaps independent checks but keeps generated-output readers after the producer", async () => {
    const events: string[] = [];
    const producerStarted = Promise.withResolvers<void>();
    const finishProducer = Promise.withResolvers<void>();
    const pending = preflightGroups(workflow.jobs.preflight!.steps, async (_steps, label) => {
        events.push(`start:${label}`);
        if (label === "dists") {
            producerStarted.resolve();
            await finishProducer.promise;
        }
        events.push(`end:${label}`);
        return true;
    });
    try {
        await producerStarted.promise;
        expect(events).toContain("start:independent-0");
        expect(events).not.toContain("start:after-build-0");
    } finally {
        finishProducer.resolve();
        await pending;
    }
    expect(events.indexOf("start:independent-0")).toBeLessThan(events.indexOf("end:dists"));
    expect(events.indexOf("start:after-build-0")).toBeGreaterThan(events.indexOf("end:dists"));
});

test("preflight and CI run the placement tests with their historical Git fixtures", async () => {
    const steps = workflow.jobs.preflight!.steps;
    const checkout = steps.find((step) => step.uses === "actions/checkout@v5");
    expect(String(checkout?.with?.["fetch-depth"])).toBe("0");
    const script = "scripts/ci/preflight-layout-manifest-and-shard-contracts.sh";
    expect(steps.find((step) => step.run === `bash ${script}`)).toMatchObject({
        if: "${{ !cancelled() }}",
        env: { GATE_PREFLIGHT_PHASE: "independent" },
    });
    expect((await Bun.file(join(root, script)).text()).split("\n")).toContain(
        "check placement-script-tests timeout 180s python3 scripts/place-ck-mc.test.py -v",
    );
});

test("split full parts partition CI, excluding Docker and missing native hosts", () => {
    expect([...ciOnlyJobs.keys()].sort()).toEqual([
        "e2e-omp",
        "e2e-opencode",
        "e2e-opencode2",
        "e2e-pi",
        "rust-mc-module-linux-arm64",
        "rust-mc-module-macos-arm64",
    ]);
    for (const lane of lanes(workflow.jobs))
        expect(["unit", "native", "host"]).toContain(area(lane.id));
    expect(area("rust-lib-archive")).toBe("native");
    expect(area("rust-mc-module-integration")).toBe("native");
    expect(area("rust-dashboard")).toBe("native");
    expect(resources("rust-dashboard")).toEqual({ cpu: 4, lock: "dashboard-cargo-build" });
    expect(area("e2e-host-opencode2")).toBe("host");
    expect(area("slow-unit")).toBe("unit");
    expect(area("check-dashboard")).toBe("unit");
});

test("shared Bun checks select exact package paths rather than archived scratch copies", async () => {
    const compiled = await Bun.file(
        join(root, "scripts/ci/preflight-check-compiled-contracts.sh"),
    ).text();
    const pins = await Bun.file(join(root, "scripts/ci/preflight-pins-and-lockfiles.sh")).text();
    const layout = await Bun.file(
        join(root, "scripts/ci/preflight-layout-manifest-and-shard-contracts.sh"),
    ).text();
    expect(compiled).toContain("cd packages/e2e-tests");
    expect(compiled).toContain("bun test ./scripts/ci-dists.test.ts");
    expect(pins).toContain("cd packages/e2e-tests");
    expect(pins).toContain("bun test ./tests/opencode2/pins.test.ts");
    // Both run from the repository root, where a plain argument is a filter
    // that would also run copies of these files under target/.
    expect(layout).toContain("bun test ./scripts/audit-packed-packages.test.ts");
    expect(layout).toContain("bun test ./scripts/ci-artifact-workflow.test.ts");
});

async function scratch<T>(body: (path: string) => Promise<T>): Promise<T> {
    await mkdir(join(root, "target/scratch"), { recursive: true });
    const path = await mkdtemp(join(root, "target/scratch/gate-test-"));
    try {
        return await body(path);
    } finally {
        await rm(path, { recursive: true, force: true });
    }
}

for (const mode of ["ci", "local"]) {
    test(`dashboard ${mode} wrapper preserves Cargo arguments, schemas and exit status`, async () =>
        scratch(async (path) => {
            const schema = "packages/dashboard/src-tauri/gen/schemas/test.json";
            await mkdir(join(path, "packages/dashboard/src-tauri/gen/schemas"), {
                recursive: true,
            });
            await mkdir(join(path, "packages/plugin"));
            await mkdir(join(path, "node_modules"));
            await Bun.write(join(path, schema), "original");
            const cargo = join(path, "cargo");
            await Bun.write(
                cargo,
                `#!/usr/bin/env bash
set -euo pipefail
printf '%s\\n' "$PWD" "$*" > "$CAPTURE"
printf regenerated > "${schema}"
exit "$CARGO_EXIT"
`,
            );
            expect(Bun.spawnSync(["chmod", "+x", cargo]).exitCode).toBe(0);
            const child = Bun.spawn(["bash", join(root, "scripts/ci/rust-dashboard-test.sh")], {
                cwd: path,
                env: {
                    ...process.env,
                    PATH: `${path}:${process.env.PATH}`,
                    CAPTURE: join(path, "capture"),
                    CARGO_EXIT: mode === "ci" ? "7" : "0",
                    GATE_DASHBOARD_WRITABLE_COPY: mode === "local" ? "1" : "0",
                },
                stdout: "pipe",
                stderr: "pipe",
            });
            expect(await child.exited).toBe(mode === "ci" ? 7 : 0);
            expect(await new Response(child.stderr).text()).toBe("");
            const [cwd, args] = (await Bun.file(join(path, "capture")).text()).trim().split("\n");
            expect(args).toBe(
                "test --manifest-path packages/dashboard/src-tauri/Cargo.toml --locked --no-fail-fast",
            );
            expect(await Bun.file(join(path, schema)).text()).toBe(
                mode === "local" ? "original" : "regenerated",
            );
            if (mode === "ci") expect(cwd).toBe(path);
            else {
                expect(cwd!.startsWith(join(path, "target/scratch/dashboard-tests."))).toBe(true);
                expect(await Bun.file(join(cwd!, schema)).text()).toBe("regenerated");
                for (const link of [
                    "packages/plugin",
                    "node_modules",
                    "packages/dashboard/src-tauri/target",
                ])
                    expect(await readlink(join(cwd!, link))).toBe(join(path, link));
            }
        }));
}

test("independent preflight checks continue after a failure and return nonzero", async () =>
    scratch(async (path) => {
        const command = `source scripts/ci/checks.sh; check broken bash -c 'exit 7'; check later printf reached; exit "$status"`;
        const child = Bun.spawn(["bash", "-euo", "pipefail", "-c", command], {
            cwd: root,
            stdout: "pipe",
            stderr: "pipe",
        });
        expect(await child.exited).toBe(1);
        expect(await new Response(child.stdout).text()).toContain("reachedPASS later");
        expect(await new Response(child.stderr).text()).toContain("FAIL broken (exit 7)");
        expect(path).toContain("gate-test-");
    }));

for (const selection of ["empty", "failed", "selected"]) {
    test(`unit wrapper refuses ${selection} selectors unless a file was selected`, async () =>
        scratch(async (path) => {
            const mock = join(path, "bun");
            await Bun.write(
                mock,
                `#!/bin/bash\nif [[ "$1" == *select-unit-shard.ts ]]; then\n case "$SELECT" in empty) exit 0;; failed) exit 9;; selected) echo ./src/example.test.ts;; esac\nelse\n printf '%s\\n' "$MAGIC_CONTEXT_DEBUG_ASSERTIONS $*" > "$CAPTURE"\nfi\n`,
            );
            const chmod = Bun.spawnSync(["chmod", "+x", mock]);
            expect(chmod.exitCode).toBe(0);
            const capture = join(path, "capture");
            const child = Bun.spawn(
                ["bash", "scripts/ci/unit-plugin-run-whole-file-plugin-shard.sh", "2"],
                {
                    cwd: root,
                    env: {
                        ...process.env,
                        PATH: `${path}:${process.env.PATH}`,
                        SELECT: selection,
                        CAPTURE: capture,
                        UNIT_MODE: "assertions",
                        RUNNER_TEMP: path,
                        GITHUB_WORKSPACE: root,
                    },
                    stdout: "pipe",
                    stderr: "pipe",
                },
            );
            const code = await child.exited;
            if (selection === "selected") {
                expect(code).toBe(0);
                expect(await Bun.file(capture).text()).toContain(
                    "1 run --cwd packages/plugin test",
                );
                expect(await Bun.file(capture).text()).toContain("./src/example.test.ts");
            } else {
                expect(code).not.toBe(0);
                expect(await Bun.file(capture).exists()).toBe(false);
            }
        }));
}

for (const probe of ["hit", "miss"]) {
    test(`daemon Cargo cache ${probe} preserves the module home and chooses a locked graph`, async () =>
        scratch(async (path) => {
            const bin = join(path, "cargo");
            await Bun.write(
                bin,
                '#!/bin/bash\nif [[ "$*" == "fetch --locked --offline" ]]; then [[ "$PROBE" == hit ]]; else [[ "$*" == "fetch --locked" ]] || exit 8; printf "%s" "$CARGO_HOME" > "$CAPTURE"; fi\n',
            );
            expect(Bun.spawnSync(["chmod", "+x", bin]).exitCode).toBe(0);
            const selected = join(path, "daemon-home");
            const capture = join(path, "fetch-home");
            const child = Bun.spawn(
                [
                    "bash",
                    "-euo",
                    "pipefail",
                    "-c",
                    'source scripts/ci/daemon-cargo-home.sh; prepare_daemon_cargo_home "$RUNNER_TEMP"; printf "SELECTED=%s\\nMODULE=%s\\n" "$DAEMON_CARGO_HOME" "$CARGO_HOME"',
                ],
                {
                    cwd: root,
                    env: {
                        ...process.env,
                        PATH: `${path}:${process.env.PATH}`,
                        PROBE: probe,
                        CAPTURE: capture,
                        CARGO_HOME: "shared-module-home",
                        RUNNER_TEMP: path,
                        GATE_DAEMON_CARGO_HOME: selected,
                    },
                    stdout: "pipe",
                    stderr: "pipe",
                },
            );
            const output = await new Response(child.stdout).text();
            expect(await child.exited).toBe(0);
            expect(output).toContain("MODULE=shared-module-home");
            if (probe === "hit") {
                expect(output).toContain("SELECTED=shared-module-home");
                expect(await Bun.file(capture).exists()).toBe(false);
            } else {
                expect(output).toContain(`SELECTED=${selected}`);
                expect(await Bun.file(capture).text()).toBe(selected);
            }
        }));
}

test(
    "package typechecks overlap and still collect every result after a failure",
    async () =>
        scratch(async (path) => {
            const clients = new Set<Socket>();
            const allStarted = Promise.withResolvers<void>();
            const barrier = createServer((client) => {
                clients.add(client);
                if (clients.size === 6) allStarted.resolve();
            });
            await new Promise<void>((ready, reject) => {
                barrier.once("error", reject);
                barrier.listen(0, "127.0.0.1", ready);
            });
            const address = barrier.address();
            if (!address || typeof address === "string")
                throw new Error("typecheck barrier not listening");
            const mock = join(path, "bun");
            await Bun.write(
                mock,
                `#!/usr/bin/env python3
import os, socket, sys

if "tsconfig.build.json" in sys.argv:
    sys.exit(0)
with socket.create_connection(("127.0.0.1", int(os.environ["BARRIER_PORT"]))) as gate:
    if gate.recv(1) != b"!":
        sys.exit("typecheck barrier closed before release")
sys.exit(7 if sys.argv[3] == "packages/cli" else 0)
`,
            );
            expect(Bun.spawnSync(["chmod", "+x", mock]).exitCode).toBe(0);
            const child = Bun.spawn(["bash", "scripts/ci/preflight-typescript-typecheck.sh"], {
                cwd: root,
                env: {
                    ...process.env,
                    PATH: `${path}:${process.env.PATH}`,
                    BARRIER_PORT: String(address.port),
                    RUNNER_TEMP: path,
                    TYPECHECK_JOBS: "6",
                },
                stdout: "pipe",
                stderr: "pipe",
            });
            const result = Promise.all([
                child.exited,
                new Response(child.stdout).text(),
                new Response(child.stderr).text(),
            ]);
            let watchdog: ReturnType<typeof setTimeout> | undefined;
            try {
                await Promise.race([
                    allStarted.promise,
                    result.then(([code, , stderr]) => {
                        throw new Error(
                            `typecheck runner exited before six jobs started (${code}): ${stderr}`,
                        );
                    }),
                    new Promise<never>((_, reject) => {
                        watchdog = setTimeout(
                            () =>
                                reject(
                                    new Error(
                                        `watchdog waiting for six concurrent typecheck jobs (saw ${clients.size})`,
                                    ),
                                ),
                            30_000,
                        );
                    }),
                ]);
                for (const client of clients) client.end("!");
            } finally {
                clearTimeout(watchdog);
                barrier.close();
                for (const client of clients) if (!client.writableEnded) client.destroy();
                await result;
            }
            const [code, stdout, stderr] = await result;
            expect(code).toBe(1);
            expect(stderr).toContain("FAIL typecheck cli (exit 7)");
            for (const packageName of [
                "plugin",
                "retina-local-fs",
                "pi-plugin",
                "dashboard",
                "e2e-tests",
            ])
                expect(stdout).toContain(`PASS typecheck ${packageName}`);
        }),
    60_000,
);
