import { expect, test } from "bun:test";
import { readdir } from "node:fs/promises";
import { resolve } from "node:path";
import openCode2Versions from "../opencode2-versions.json";
import { failedRequiredJobs, slowUnitRequired } from "./check-ci-results";

const root = resolve(import.meta.dir, "../../..");
const text = await Bun.file(resolve(root, ".github/workflows/ci.yml")).text();
const releaseText = await Bun.file(resolve(root, ".github/workflows/release.yml")).text();
const waitActionText = await Bun.file(resolve(root, ".github/actions/wait-ci-artifact/action.yml")).text();
const differentialBase = (await Bun.file(resolve(root, ".github/standalone-differential-base")).text())
    .split(/\r?\n/)
    .find((line) => line.trim().length > 0 && !line.trim().startsWith("#"))
    ?.trim();
type Step = { name?: string; run?: string; if?: string; uses?: string; with?: Record<string, string>; env?: Record<string, string>; "timeout-minutes"?: number; "working-directory"?: string };
type Job = { name: string; "runs-on"?: string; needs?: string[]; if?: string; env?: Record<string, string>; "timeout-minutes"?: number; permissions?: Record<string, string>; steps: Step[]; strategy?: { "fail-fast": boolean; matrix: { shard?: number[]; mode?: string[]; version?: string[]; include?: Record<string, string>[] } } };
const workflow = Bun.YAML.parse(text) as { jobs: Record<string, Job> };
// Inspect the commands CI actually invokes, not a second copy of their shell bodies.
for (const job of Object.values(workflow.jobs)) {
    for (const step of job.steps) {
        const shared = step.run?.match(/^bash (scripts\/ci\/[\w-]+\.sh)(?: |$)/);
        if (shared) step.run += `\n${await Bun.file(resolve(root, shared[1]!)).text()}`;
    }
}
const releaseWorkflow = Bun.YAML.parse(releaseText) as { jobs: Record<string, Job> };
const allWorkflowDocuments = await Promise.all(
    (await readdir(resolve(root, ".github/workflows")))
        .filter((file) => /\.ya?ml$/.test(file))
        .map(async (file) => ({
            file,
            workflow: Bun.YAML.parse(await Bun.file(resolve(root, ".github/workflows", file)).text()) as { jobs: Record<string, Job> },
        })),
);
const waitAction = Bun.YAML.parse(waitActionText) as { inputs: Record<string, { description: string; default?: string; required: boolean }>; runs: { steps: Array<{ env?: Record<string, string>; run?: string }> } };

test("workflows install Bun through the local retry action", () => {
    const directSetup = allWorkflowDocuments.flatMap(({ file, workflow: current }) =>
        Object.entries(current.jobs).flatMap(([id, job]) =>
            (job.steps ?? [])
                .filter((step) => /^oven-sh\/setup-bun(?:@|$)/i.test(step.uses ?? ""))
                .map((step) => `${file}:${id}: ${step.uses}`),
        ),
    );
    expect(directSetup).toEqual([]);
});

test("Linux workspace installs use the registry-first package-cache fallback", () => {
    const bypasses = allWorkflowDocuments.flatMap(({ file, workflow: current }) =>
        Object.entries(current.jobs).flatMap(([id, job]) =>
            (job.steps ?? [])
                .filter((step) => /(?:^|\n)\s*(?:bash scripts\/ci\/install-workspace\.sh|bun install --frozen-lockfile)/.test(step.run ?? ""))
                .filter((step) => job["runs-on"]?.startsWith("ubuntu") ||
                    (file === "dashboard-release.yml" && step.if !== "runner.os != 'Linux'"))
                .map((step) => `${file}:${id}: ${step.name ?? step.run}`),
        ),
    );
    expect(bypasses).toEqual([]);
    const preflightInstall = workflow.jobs.preflight!.steps.find((step) =>
        step.uses === "./.github/actions/install-workspace",
    );
    expect(preflightInstall?.with?.["save-cache"]).toBe("true");
});

test("summary requires every job and always runs", () => {
    const summary = workflow.jobs["ci-summary"]!;
    expect(summary.name).toBe("CI (required)");
    expect(summary.if).toBe("${{ always() }}");
    expect([...summary.needs!].sort()).toEqual(Object.keys(workflow.jobs).filter((job) => job !== "ci-summary").sort());
});

test("summary rejects failed, cancelled, skipped and missing legs", () => {
    const required = ["first", "second"];
    expect(failedRequiredJobs(required, { first: { result: "success" }, second: { result: "success" } })).toEqual([]);
    for (const result of ["failure", "cancelled", "skipped", "", undefined]) {
        expect(failedRequiredJobs(required, { first: { result: "success" }, second: { result } })).toEqual(["second"]);
    }
    expect(failedRequiredJobs(required, { first: { result: "success" } })).toEqual(["second"]);
    expect(() => failedRequiredJobs([], {})).toThrow();
});

test("slow units are required on nightly and check branches, but may skip only on fast runs", () => {
    const job = workflow.jobs["slow-unit"]!;
    expect(job.if).toBe("github.event_name == 'schedule' || startsWith(github.ref, 'refs/heads/train/check-')");
    expect(job.strategy).toEqual({ "fail-fast": false, matrix: { mode: ["normal", "assertions"] } });
    expect(slowUnitRequired("schedule", "refs/heads/master")).toBe(true);
    expect(slowUnitRequired("push", "refs/heads/train/check-pr-123")).toBe(true);
    for (const [event, ref] of [["push", "refs/heads/master"], ["pull_request", "refs/pull/123/merge"], ["push", "refs/heads/train/other"]]) {
        expect(slowUnitRequired(event, ref)).toBe(false);
    }
    expect(failedRequiredJobs(["slow-unit"], { "slow-unit": { result: "skipped" } }, ["slow-unit"])).toEqual([]);
    expect(failedRequiredJobs(["slow-unit"], { "slow-unit": { result: "skipped" } })).toEqual(["slow-unit"]);
    expect(failedRequiredJobs(["slow-unit"], {}, ["slow-unit"])).toEqual(["slow-unit"]);
    expect(failedRequiredJobs(["slow-unit"], { "slow-unit": { result: "failure" } }, ["slow-unit"])).toEqual(["slow-unit"]);
    for (const id of ["publish-npm", "publish-npm-pi", "publish-npm-cli", "github-release"]) {
        expect(releaseWorkflow.jobs[id]!.needs).toContain("slow-unit");
        expect(releaseWorkflow.jobs[id]!.if).toContain("needs.slow-unit.result == 'success'");
    }
    expect(releaseWorkflow.jobs["slow-unit"]!.if).toBeUndefined();
});

test("dists publish before independent checks without removing preflight gates", () => {
    const preflight = workflow.jobs.preflight!;
    const publish = preflight.steps.findIndex((step) => step.uses === "actions/upload-artifact@v4");
    expect(publish).toBeGreaterThan(preflight.steps.findIndex((step) => step.name === "Check compiled contracts"));
    for (const name of ["Layout, manifest and shard contracts", "Format check", "TypeScript typecheck", "Lint"]) {
        const index = preflight.steps.findIndex((step) => step.name === name);
        expect(index).toBeGreaterThan(publish);
        expect(preflight.steps[index]!.if).toBe("${{ !cancelled() }}");
    }
    expect(workflow.jobs["ci-summary"]!.needs).toContain("preflight");
});

test("native producers start without waiting for unrelated preflight checks", () => {
    for (const id of ["rust-clippy", "rust-lib-archive", "rust-mc-module-integration", "rust-workspace-crates", "rust-dashboard"]) {
        expect(workflow.jobs[id]!.needs).toBeUndefined();
        expect(workflow.jobs["ci-summary"]!.needs).toContain(id);
    }
});

test("dashboard Rust backend runs locked tests with Linux dependencies and sibling fixtures", async () => {
    const job = workflow.jobs["rust-dashboard"]!;
    expect(job).toBeDefined();
    expect(job.if).toBeUndefined();
    expect(job.steps[0]!.uses).toBe("actions/checkout@v5");
    expect(job.steps.some((step) => step.uses === "./.github/actions/setup-bun")).toBe(true);
    // One fixed Rust, so a new release can't break CI by itself.
    expect(job.steps.some((step) => /^dtolnay\/rust-toolchain@\d+\.\d+\.\d+$/.test(step.uses ?? ""))).toBe(
        true,
    );
    const invocation = (step: Step) => step.run?.split("\n", 1)[0];
    const aptSetup = "scripts/ci/rust-dashboard-install-linux-dependencies.sh";
    const install = job.steps.findIndex((step) => step.uses === "./.github/actions/install-workspace");
    const native = job.steps.findIndex((step) => invocation(step) === `bash ${aptSetup}`);
    const tests = job.steps.findIndex((step) => step.run?.startsWith("bash scripts/ci/rust-dashboard-test.sh"));
    expect(install).toBeGreaterThan(-1);
    expect(native).toBeGreaterThan(-1);
    expect(tests).toBeGreaterThan(Math.max(install, native));
    expect(job.steps[tests]!.run).toContain("cargo test --manifest-path packages/dashboard/src-tauri/Cargo.toml --locked");
    expect(job.steps[tests]!.if).toBeUndefined();

    const dashboardRelease = await Bun.file(resolve(root, ".github/workflows/dashboard-release.yml")).text();
    expect(dashboardRelease).toContain(`run: bash ${aptSetup} xdg-utils`);
    const aptInstaller = await Bun.file(resolve(root, aptSetup)).text();
    const basePackages = aptInstaller.match(/^packages=\((.*?) "\$@"\)$/m)?.[1]?.split(/\s+/).sort();
    expect(basePackages).toEqual(["libappindicator3-dev", "librsvg2-dev", "libwebkit2gtk-4.1-dev", "patchelf"]);

    const cache = job.steps.find((step) => step.uses === "actions/cache@v4")!;
    expect(cache).toBeDefined();
    expect(job.steps.indexOf(cache)).toBeLessThan(tests);
    expect(cache.with!.key).toContain("hashFiles('packages/dashboard/src-tauri/Cargo.lock')");
    expect(cache.with!.path!.trim().split(/\n\s*/)).toEqual(["~/.cargo/registry", "~/.cargo/git", "packages/dashboard/src-tauri/target"]);
    expect(workflow.jobs["ci-summary"]!.needs).toContain("rust-dashboard");
    expect(workflow.jobs["rust-crates"]!.needs).toContain("rust-dashboard");
    const manifest = await Bun.file(resolve(root, "packages/e2e-tests/mode-manifest.json")).json();
    expect(manifest.header).toContain("rust-dashboard");
});

test("registry SDK graph has no retired git workspace patches", async () => {
    const manifest = await Bun.file(resolve(root, "Cargo.toml")).text();
    const lock = await Bun.file(resolve(root, "Cargo.lock")).text();
    expect(manifest).not.toContain('[patch."https://github.com/cortexkit/subconscious"]');
    expect(lock).not.toContain("[[patch.unused]]");
});

test("artifact consumers check out the source and verify artifacts before running tests", () => {
    for (const id of ["unit-plugin", "unit-pi-plugin", "slow-unit", "check-plugin-compat", "e2e-opencode", "e2e-opencode2", "e2e-pi", "e2e-omp", "e2e-host-opencode", "e2e-host-opencode2", "e2e-host-pi", "e2e-host-omp", "rust-mc-module-lib"]) {
        const job = workflow.jobs[id]!;
        expect(job.steps[0]!.uses).toBe("actions/checkout@v5");
        expect(job.steps.some((step) => step.uses === "./.github/actions/restore-ci-dists" || step.uses === "./.github/actions/wait-ci-artifact")).toBe(true);
        const gate = job.steps.findIndex((step) => step.uses === "./.github/actions/restore-ci-dists" || step.uses === "./.github/actions/wait-ci-artifact");
        for (const [index, step] of job.steps.entries()) {
            if (step.run && (/cargo (test |nextest run )|bun (test |run --cwd .*? test\b)/.test(step.run) || step.name?.startsWith("Smoke"))) {
                expect(index).toBeGreaterThan(gate);
            }
        }
    }
    expect(workflow.jobs["e2e-host-opencode"]!.strategy).toEqual({ "fail-fast": false, matrix: { shard: [0, 1, 2, 3] } });
    expect(workflow.jobs["e2e-host-opencode2"]!.strategy).toEqual({ "fail-fast": false, matrix: { shard: [0, 1, 2], version: openCode2Versions.compatibility } });
    const omp = workflow.jobs["e2e-host-omp"]!;
    expect(omp.strategy).toEqual({ "fail-fast": false, matrix: { version: ["18.2.6", "19.4.3"] } });
    const selectedHost = omp.steps.findIndex((step) =>
        step.uses === "./.github/actions/install-workspace" && step.with?.installer === "omp");
    expect(selectedHost).toBeGreaterThan(0);
    expect(selectedHost).toBeLessThan(omp.steps.findIndex((step) => step.uses === "./.github/actions/restore-ci-dists"));
    expect(omp.steps[selectedHost]!.with).toMatchObject({ version: "${{ matrix.version }}", "save-cache": "true" });
});

test("same-run artifact downloads retry transient failures and guard consumers", () => {
    const ciConsumers = ["rust-mc-module-lib"];
    const actualCiConsumers = Object.entries(workflow.jobs)
        .filter(([, job]) => job.steps.some((step) => step.run?.includes("scripts/download-ci-artifact.py") && /--artifact-(?:id|name)/.test(step.run)))
        .map(([id]) => id)
        .sort();
    expect(actualCiConsumers).toEqual([...ciConsumers].sort());

    const actualReleaseConsumers = Object.entries(releaseWorkflow.jobs)
        .filter(([, job]) => job.steps.some((step) => step.run?.includes("scripts/download-ci-artifact.py")))
        .map(([id]) => id);
    expect(actualReleaseConsumers).toEqual([]);
    const actualRetryConsumers = allWorkflowDocuments.flatMap(({ file, workflow: current }) =>
        Object.entries(current.jobs)
            .filter(([, job]) => (job.steps ?? []).some((step) => step.run?.includes("scripts/download-ci-artifact.py") && /--artifact-(?:id|name)/.test(step.run)))
            .map(([id]) => `${file}:${id}`),
    ).sort();
    expect(actualRetryConsumers).toEqual([
        "ci-rust-windows.yml:rust-windows-lib",
        "ci-rust-windows.yml:rust-windows-lib-probes",
        "ci-rust-windows.yml:rust-windows-lib-timing",
        "ci.yml:rust-mc-module-lib",
        "ck-mc-release.yml:assemble",
        "ck-mc-release.yml:oldest-macos",
        "ck-mc-release.yml:publish",
    ]);
    for (const { workflow: current } of allWorkflowDocuments) {
        expect(Object.values(current.jobs).flatMap((job) => job.steps ?? []).filter((step) => step.uses?.startsWith("actions/download-artifact@"))).toEqual([]);
    }
    for (const id of ciConsumers) {
        const job = workflow.jobs[id]!;
        const downloadIndex = job.steps.findIndex((step) => step.run?.includes("scripts/download-ci-artifact.py"));
        const download = job.steps[downloadIndex]!;
        const guardIndex = job.steps.findIndex((step) => step.run?.includes("artifact not downloaded"));
        const testIndex = job.steps.findIndex((step) => step.run?.includes("cargo nextest run"));
        expect(download.run).toContain("--artifact-id");
        expect(download.env!.GH_TOKEN).toBe("${{ github.token }}");
        expect(guardIndex).toBeGreaterThan(downloadIndex);
        expect(guardIndex).toBeLessThan(testIndex);
    }

});

test("a ck-mc tag publishes the candidate it names and builds nothing", () => {
    const release = allWorkflowDocuments.find(({ file }) => file === "ck-mc-release.yml")!.workflow;
    const { verify, build, publish, ...afterBuild } = release.jobs;
    expect(build!.if).toBe("github.event_name == 'workflow_dispatch'");
    // Without a condition of its own, a job is skipped with the one it needs.
    expect(Object.keys(afterBuild).sort()).toEqual(["assemble", "oldest-macos"]);
    for (const job of Object.values(afterBuild)) {
        expect(job.if).toBeUndefined();
        expect(job.needs).toContain("build");
    }
    expect(publish!.if).toBe("github.event_name == 'push' && github.ref_type == 'tag'");
    expect(publish!.needs as unknown).toBe("verify");
    const source = verify!.steps.find((step) => step.run?.includes("ck-mc-release.py source"))!.run!;
    expect(source).toMatch(/== push \]\]; then[\s\S]*candidate-run[\s\S]*else[\s\S]*verify-ck-mc/);
    const commands = publish!.steps.map((step) => step.run ?? step.uses ?? "");
    const fetched = commands.findIndex((command) => command.includes("--artifact-name ck-mc-release-assets --run-id"));
    expect(commands[fetched]).toContain("verify-candidate");
    expect(commands.findIndex((command) => command.includes("gh release create"))).toBeGreaterThan(fetched);
    expect(commands.join("\n")).not.toMatch(/cargo|ck-mc-build|macos-module-app/);
    // A rehearsal's tag must never reach the line that makes a release public.
    expect(commands.at(-1)).toMatch(
        /== ck-mc-rehearsal-\* \]\]; then\n\s*gh release delete[^\n]*\n[^\n]*\nelse\n\s*gh release edit [^\n]*--draft=false[^\n]*\nfi\s*$/,
    );
    expect(commands.join("\n").match(/--draft=false/g)).toHaveLength(1);
});

function expectIntelStdlib(job: Job, compile: Step) {
    const toolchain = job.steps.findIndex((step) => step.uses?.startsWith("dtolnay/rust-toolchain@"));
    const install = job.steps.find((step) => step.run?.startsWith("rustup target add x86_64-apple-darwin\n"))!;
    expect(toolchain).toBeGreaterThanOrEqual(0);
    expect(job.steps.indexOf(install)).toBeGreaterThan(toolchain);
    expect(job.steps.indexOf(install)).toBeLessThan(job.steps.indexOf(compile));
    expect(install["working-directory"]).toBe("${{ github.workspace }}");
    expect(install.run).toContain("$(rustup target list --installed)");
    expect(install.run).toMatch(/if ! grep -Fxq x86_64-apple-darwin <<< "\$installed"; then\n  echo '::error::[^\n]+\n  exit 1\nfi/);
    return install;
}

test("ck-mc builds the Intel macOS package on Apple silicon and assembles all six targets", () => {
    const release = allWorkflowDocuments.find(({ file }) => file === "ck-mc-release.yml")!.workflow;
    const build = release.jobs.build!;
    const rows = build.strategy!.matrix.include!;
    const targets = ["darwin-arm64", "darwin-x64", "linux-x64", "linux-arm64", "windows-x64", "windows-arm64"];
    expect(rows.map((row) => row.target)).toEqual(targets);
    expect(rows.filter((row) => row.target?.startsWith("darwin-"))).toEqual([
        { target: "darwin-arm64", runner: "macos-latest", host: "aarch64-apple-darwin" },
        { target: "darwin-x64", runner: "macos-latest", host: "x86_64-apple-darwin" },
    ]);
    expect(build.env?.RELEASE_HOST).toBe("${{ matrix.host }}");
    expect(build.env?.RELEASE_DIR).toBe("${{ matrix.target == 'darwin-arm64' && 'target/release' || format('target/{0}/release', matrix.host) }}");
    const toolchain = build.steps.find((step) => step.uses === "dtolnay/rust-toolchain@master")!;
    expect(toolchain.with?.toolchain).toBe("${{ matrix.target == 'darwin-x64' && '1.100.1' || format('1.100.1-{0}', matrix.host) }}");
    const verifyHost = build.steps.find((step) => step.name === "Verify native runner and Rust host")!;
    expect(verifyHost.run).toContain('"$RUNNER_OS:$RUNNER_ARCH:$RELEASE_HOST" != macOS:ARM64:x86_64-apple-darwin');
    expect(verifyHost.run).toContain("expected_host=aarch64-apple-darwin");
    const compile = build.steps.find((step) => step.name === "Build the release binary")!;
    expect(compile.run).toContain('elif [[ "$RELEASE_TARGET" == darwin-x64 ]]; then\n  bash scripts/ck-mc-build.sh build "$RELEASE_HOST"');
    expect(expectIntelStdlib(build, compile).if).toBe("matrix.target == 'darwin-x64'");
    const probe = build.steps.find((step) => step.run?.startsWith("python scripts/ck-mc-release.py verify-target"))!;
    expect(probe.if).toBe("runner.os != 'Windows'");
    expect(probe.run?.trim()).toBe('python scripts/ck-mc-release.py verify-target target/release-assets "$RELEASE_TARGET" "$RELEASE_VERSION" "$RELEASE_REVISION"');

    const download = release.jobs.assemble!.steps.find((step) => step.run?.includes("ck-mc-build-$target"))!;
    expect(download.run?.match(/for target in (.+); do/)?.[1]?.split(" ")).toEqual(targets);
});

test("ck-mc assembly waits for both finished macOS ZIPs to start on their oldest native runners", () => {
    const release = allWorkflowDocuments.find(({ file }) => file === "ck-mc-release.yml")!.workflow;
    const { assemble, "oldest-macos": oldestMacos } = release.jobs;
    expect(assemble!.needs).toContain("build");
    expect(assemble!.needs).toContain("oldest-macos");
    expect(oldestMacos!["runs-on"]).toBe("${{ matrix.runner }}");
    expect(oldestMacos!.strategy).toEqual({
        "fail-fast": false,
        matrix: { include: [
            { target: "darwin-arm64", runner: "macos-15" },
            { target: "darwin-x64", runner: "macos-15-intel" },
        ] },
    });
    expect(oldestMacos!.env?.RELEASE_TARGET).toBe("${{ matrix.target }}");
    expect(oldestMacos!.steps.find((step) => step.name === "Download the macOS build")?.run).toContain('"ck-mc-build-$RELEASE_TARGET"');
    const start = oldestMacos!.steps.find((step) => step.name === "Start it like a fresh download")!;
    expect(start.if).toBeUndefined();
    expect(start.run).toContain('shasum -a 256 --check "ck-mc-$RELEASE_TARGET.zip.sha256"');
    expect(start.run).toContain('ditto -x -k "ck-mc-$RELEASE_TARGET.zip" unpacked');
    expect(start.run).toContain("spctl --assess");
    expect(start.run).toContain('"$program" --print-fences');
});

test("macOS CI tests the release features natively on both processors", () => {
    const native = allWorkflowDocuments.find(({ file }) => file === "ci-macos-native.yml")!.workflow;
    const arm64 = native.jobs["rust-mc-module-macos-arm64"]!;
    const x64 = native.jobs["rust-mc-module-macos-x64"]!;
    for (const [job, arch, runner, triple] of [
        [arm64, "arm64", "macos-15", "aarch64-apple-darwin"],
        [x64, "x64", "macos-15-intel", "x86_64-apple-darwin"],
    ] as const) {
        expect(job.name).toBe(`Rust (mc-module native macOS ${arch})`);
        expect(job["runs-on"]).toBe(runner);
        expect(job.if).toBeUndefined();
        expect(job.steps.find((step) => step.name === "Test release features natively")).toMatchObject({
            run: `bash scripts/ci/rust-mc-module-native-test.sh ${triple}`,
            env: { CARGO_PROFILE_CI_TEST_DEBUG: "0", CARGO_PROFILE_CI_TEST_OPT_LEVEL: "0" },
        });
    }
    expect(x64["timeout-minutes"]!).toBeGreaterThan(arm64["timeout-minutes"]!);
    expect(expectIntelStdlib(x64, x64.steps.find((step) => step.name === "Test release features natively")!).if).toBeUndefined();
});

test("ck-mc signs and checks the macOS app ZIP of a candidate", () => {
    const release = allWorkflowDocuments.find(({ file }) => file === "ck-mc-release.yml")!.workflow;
    const build = release.jobs.build!;
    const steps = build.steps;
    const appAction = "cortexkit/commons/.github/actions/macos-module-app@7496e7d39c2d47b0b9532eefeb94333fb994ec15";
    const macOnly = "runner.os == 'macOS'";
    const appBuild = steps.find((step) => step.uses === appAction && step.with?.mode === "build")!;
    const appCheck = steps.find((step) => step.uses === appAction && step.with?.mode === "check")!;
    const expected = {
        "module-id": "magic-context",
        version: "${{ env.RELEASE_VERSION }}",
        notices: "${{ env.RELEASE_DIR }}/THIRD-PARTY-NOTICES.md",
    };
    expect(appBuild?.if).toBe(macOnly);
    expect(appBuild.with).toMatchObject({
        ...expected,
        program: "${{ env.RELEASE_DIR }}/ck-mc",
        output: "target/macos-app",
        identity: "${{ steps.signing.outputs.identity }}",
        "api-key-path": "${{ runner.temp }}/ck-mc-release.p8",
        "api-key-id": "${{ secrets.APPLE_API_KEY }}",
        "api-issuer-id": "${{ secrets.APPLE_API_ISSUER }}",
    });
    expect(appCheck?.if).toBe(macOnly);
    expect(appCheck.with).toMatchObject({
        ...expected,
        archive: "${{ steps.app.outputs.archive }}",
        "team-id": "5R5846NBPW",
        notarized: "true",
    });

    const key = steps.find((step) => step.name === "Write the App Store Connect key")!;
    const cleanup = steps.find((step) => step.name === "Remove signing credentials")!;
    expect(key?.if).toBe(macOnly);
    expect(key.run).toMatch(/umask 077[\s\S]*> "\$RUNNER_TEMP\/ck-mc-release\.p8"/);
    expect(cleanup?.if).toBe(`always() && ${macOnly}`);
    expect(cleanup.run).toContain('"$RUNNER_TEMP/ck-mc-release.p8"');

    const stage = steps.find((step) => step.name === "Stage only the checked macOS ZIP")!;
    const notices = steps.find((step) => step.name === "Check the third-party notices in the final ZIP")!;
    expect(stage?.if).toBe(macOnly);
    expect(stage.env?.MACOS_ARCHIVE).toBe("${{ steps.app.outputs.archive }}");
    expect(stage.run).toContain('mv "$MACOS_ARCHIVE" "target/release-assets/ck-mc-$RELEASE_TARGET.zip"');
    expect(notices?.if).toBeUndefined();
    expect(notices?.with?.mode).toBe("check");
    const releaseOrder = [
        steps.findIndex((step) => step.name === "Import Developer ID certificate"),
        steps.indexOf(key), steps.indexOf(appBuild), steps.indexOf(appCheck), steps.indexOf(cleanup),
        steps.indexOf(stage), steps.indexOf(notices),
        steps.findIndex((step) => step.run?.startsWith("python scripts/ck-mc-release.py verify-target")),
        steps.findIndex((step) => step.uses === "actions/upload-artifact@v4"),
    ];
    expect(releaseOrder.every((index, i) => index > (releaseOrder[i - 1] ?? -1))).toBe(true);
    expect(steps[releaseOrder.at(-1)!]!.with?.path).toBe("target/release-assets/");
});

test("artifact waits allow runner queue time without extending the producer runtime", () => {
    expect(waitAction.inputs["max-wait-minutes"]).toEqual({
        description: "Optional total-wait override; must be at least the producer timeout",
        required: false,
    });
    expect(waitAction.runs.steps[0]!.env!.WAIT_TIMEOUT).toBe("${{ inputs.timeout-minutes }}");
    expect(waitAction.runs.steps[0]!.env!.WAIT_MAX_WAIT).toBe("${{ inputs.max-wait-minutes }}");
    expect(waitAction.runs.steps[0]!.run).toContain("--timeout-minutes \"$WAIT_TIMEOUT\"");
    expect(waitAction.runs.steps[0]!.run).toContain('if [[ -n "$WAIT_MAX_WAIT" ]]');
    expect(waitAction.runs.steps[0]!.run).toContain("--max-wait-minutes \"$WAIT_MAX_WAIT\"");
});

test("cache oracle and separate OC2 regressions run exactly once even after a suite failure", () => {
    const oracle = workflow.jobs["e2e-host-opencode"]!.steps.filter((step) => step.run?.includes("src/cache-analysis.test.ts"));
    expect(oracle).toHaveLength(1);
    expect(oracle[0]!.if).toContain("matrix.shard == 0");
    expect(oracle[0]!.if).toContain("!cancelled()");
    const regressions = workflow.jobs["e2e-host-opencode2"]!.steps.filter((step) => step.run?.includes("store-generation-conversion.test.ts"));
    expect(regressions).toHaveLength(1);
    expect(regressions[0]!.run).toContain("marker-s3-runtime.test.ts || status=1");
    expect(regressions[0]!.if).toContain("matrix.shard == 0");
    expect(regressions[0]!.if).toContain("!cancelled()");
});

test("OpenCode 2.3.0 runs only the notification guard outside the compatibility matrix", () => {
    const job = workflow.jobs["e2e-host-opencode2-230-notifications"];
    expect(job).toBeDefined();
    expect(job?.strategy).toBeUndefined();
    expect(job?.env?.MC_E2E_OPENCODE2_VERSION).toBe("2.3.0");
    expect(job?.steps.find((step) => step.uses === "./.github/actions/install-workspace" && step.with?.installer === "oc2")?.with?.version).toBe("2.3.0");
    const tests = job?.steps.flatMap((step) => step.run?.match(/^bun test .*$/gm) ?? []);
    expect(tests).toEqual(["bun test tests/opencode2/hidden-run-notifications.test.ts"]);
    expect(openCode2Versions.compatibility).not.toContain("2.3.0");
});

test("only the Windows tests build SQLite without waiting for the disk", async () => {
    const without = allWorkflowDocuments.filter(({ workflow: current }) => JSON.stringify(current).includes("SQLITE_NO_SYNC"));
    expect(without.map(({ file }) => file)).toEqual(["ci-rust-windows.yml"]);
    // The variable replaces the flags that every other build takes from here.
    const flags = (await Bun.file(resolve(root, ".cargo/config.toml")).text()).match(/^LIBSQLITE3_FLAGS = "(.+)"$/m)?.[1];
    expect(flags).toBeString();
    expect(flags).not.toContain("NO_SYNC");
    const windows = without[0]!.workflow as { env?: Record<string, string> };
    expect(windows.env?.LIBSQLITE3_FLAGS).toBe(`${flags} -DSQLITE_NO_SYNC`);
});

test("Rust archive consumers preserve all lib partitions and remaining target kinds", () => {
    const lib = workflow.jobs["rust-mc-module-lib"]!;
    expect(lib.strategy).toEqual({ "fail-fast": false, matrix: { shard: [1, 2, 3, 4] } });
    for (const id of ["rust-mc-module-lib"]) {
        const job = workflow.jobs[id]!;
        const wait = job.steps.find((step) => step.uses === "./.github/actions/wait-ci-artifact")!;
        expect(wait.with!.producer).toBe(workflow.jobs["rust-lib-archive"]!.name);
        expect(Number(wait.with!["timeout-minutes"])).toBe(workflow.jobs["rust-lib-archive"]!["timeout-minutes"]!);
        expect(job["timeout-minutes"]).toBe(90);
        expect(job.steps.some((step) => step.run?.includes("--archive-file ci-rust-lib/archive.tar.zst"))).toBe(true);
        expect(job.steps.some((step) => step.run?.includes("--failure-output immediate-final"))).toBe(true);
    }
    const commands = workflow.jobs["rust-mc-module-integration"]!.steps.map((step) => step.run ?? "").join("\n");
    expect(commands).toContain("--test '*' --bins --no-fail-fast");
    expect(commands).toContain("--doc --no-fail-fast");
    for (const job of Object.values(workflow.jobs)) {
        for (const step of job.steps) {
            for (const line of (step.run ?? "").split("\n")) {
                if (/cargo test/.test(line) && !/--list/.test(line)) expect(line).toContain("--no-fail-fast");
            }
        }
    }
});

test("Windows uses an independent archive per native target and feature set", async () => {
    type WindowsJob = Omit<Job, "needs" | "strategy" | "steps"> & {
        needs?: string | string[];
        "runs-on": string;
        outputs?: Record<string, string>;
        steps: (Omit<Step, "timeout-minutes"> & { id?: string; "continue-on-error"?: boolean; "timeout-minutes"?: number | string })[];
        strategy: { "fail-fast": boolean; matrix: { target: string[]; mode?: string[]; lane?: string[]; part?: number[]; include: { target: string; runner: string }[] } };
    };
    const windows = Bun.YAML.parse(await Bun.file(resolve(root, ".github/workflows/ci-rust-windows.yml")).text()) as { name: string; jobs: Record<string, WindowsJob>; env: Record<string, string> };
    expect(windows.name).toBe("CI (Windows Rust)");
    const archiveId = "rust-windows-lib-archive";
    const partition = windows.jobs["rust-windows-lib"]!;
    const producer = windows.jobs[archiveId]!;
    const probe = windows.jobs["rust-windows-lib-probes"]!;
    const nonLib = windows.jobs["rust-windows"]!;
    const linuxNextest = workflow.jobs["rust-lib-archive"]!.steps.find((step) => step.uses === "taiki-e/install-action@v2")!.with!.tool;
    for (const job of [producer, partition, probe, nonLib]) {
        expect(job["runs-on"]).toBe("${{ matrix.runner }}");
        expect(job.strategy["fail-fast"]).toBe(false);
        expect(job.strategy.matrix.target).toEqual(["x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"]);
        expect(job.strategy.matrix.include).toEqual([
            { target: "x86_64-pc-windows-msvc", runner: "windows-latest" },
            { target: "aarch64-pc-windows-msvc", runner: "windows-11-arm" },
        ]);
        expect(job.strategy.matrix.mode).toEqual(job === probe ? undefined : ["default", "live"]);
        expect(job.strategy.matrix.lane).toEqual(job === nonLib ? ["non-lib", "scenarios"] : undefined);
        const logs = job.steps.find((step) => step.with?.path === "target/windows-rust-logs/");
        expect(logs?.if).toBe("${{ always() }}");
        expect(logs?.with?.name).toContain("matrix.target");
    }
    const tool = producer.steps.find((step) => step.uses === "taiki-e/install-action@v2");
    expect(tool?.with).toEqual({ tool: linuxNextest, fallback: "none" });
    expect(Number(tool?.["timeout-minutes"])).toBeGreaterThan(0);
    expect(producer.needs).toBeUndefined();
    expect(nonLib.needs).toBeUndefined();
    expect(nonLib.steps.some((step) => step.name === "Run Cargo-dependent library tests")).toBe(false);
    const publish = producer.steps.findIndex((step) => step.name === "Publish lib archive");
    expect(publish).toBeGreaterThan(0);
    expect(producer.steps[publish + 1]).toMatchObject({
        id: "cargo-lib", name: "Run Cargo-dependent library tests", "continue-on-error": true,
        run: 'bash scripts/ci/rust-windows-lib-archive.sh "${{ matrix.mode }}" cargo-lib',
    });
    for (const target of producer.strategy.matrix.target) {
        for (const mode of producer.strategy.matrix.mode!) {
            expect(producer.outputs?.[`${target}-${mode}`]).toBe(
                "${{ matrix.target == '" + target + "' && matrix.mode == '" + mode + "' && steps.cargo-lib.outcome || '' }}",
            );
        }
    }
    const partCount = Number(windows.env.MC_WINDOWS_LIB_PARTS);
    expect(partCount).toBeGreaterThan(1);
    expect(partition.strategy.matrix.part).toEqual(Array.from({ length: partCount }, (_, index) => index + 1));
    expect(partCount).toBe(4);
    for (const [job, run] of [[partition, "Run lib partition"], [probe, "Run existing lib probes from the default archive"]] as const) {
        expect(job.needs).toBe(archiveId);
        expect(job.if).toBe("${{ !cancelled() }}");
        const wait = job.steps.findIndex((step) => step.uses === "./.github/actions/wait-ci-artifact");
        const download = job.steps.findIndex((step) => step.run?.includes("scripts/download-ci-artifact.py --artifact-id"));
        expect(job.steps[wait]?.with?.producer).toBe(job === probe ? producer.name.replace("${{ matrix.mode }}", "default") : producer.name);
        expect(download).toBeGreaterThan(wait);
        expect(job.steps.findIndex((step) => step.name === run)).toBeGreaterThan(download);
    }
    expect(partition.steps.find((step) => step.name === "Run lib partition")?.["timeout-minutes"]).toBe("${{ fromJSON(env.MC_WINDOWS_LIB_STEP_CAPS)[matrix.part] }}");
    expect(partition.steps.find((step) => step.name === "Check every selected test executed and print timings")?.run).toContain("rust-windows-lib-results.sh");
    expect(partition.steps.find((step) => step.with?.path === "target/windows-rust-logs/")?.with?.name).toContain("matrix.part");
    expect(windows.jobs["rust-windows-lib-summary"]?.needs).toEqual([
        archiveId, "rust-windows-lib", "rust-windows", "rust-windows-lib-timing", "rust-windows-long-head",
    ]);
    expect(windows.jobs["rust-windows-lib-summary"]?.steps.find((step) => step.env?.GH_TOKEN)?.env?.MC_WINDOWS_CARGO_TEST_OUTCOMES)
        .toBe("${{ toJSON(needs.rust-windows-lib-archive.outputs) }}");
});

test("every Windows library part has the same hang guard, inside its job's limit", () => {
    const windows = allWorkflowDocuments.find(({ file }) => file === "ci-rust-windows.yml")!.workflow as typeof workflow & { env: Record<string, string> };
    const stepCaps = JSON.parse(windows.env.MC_WINDOWS_LIB_STEP_CAPS!) as number[];
    expect(stepCaps).toHaveLength(Number(windows.env.MC_WINDOWS_LIB_PARTS) + 1);
    expect(stepCaps[0]).toBe(0);
    // Which part is the longest changes with every new test, because tests are
    // divided by a hash. The longest part seen took 31 minutes on a slow runner.
    const [cap, ...others] = stepCaps.slice(1);
    expect(others.every((other) => other === cap)).toBe(true);
    expect(cap!).toBeGreaterThanOrEqual(40);
    // Setup, the download and the report need their time beside the tests.
    expect(windows.jobs["rust-windows-lib"]!["timeout-minutes"]).toBeGreaterThanOrEqual(cap! + 15);
});

test("Windows archive-only consumers have no network tool install steps", () => {
    const windows = allWorkflowDocuments.find(({ file }) => file === "ci-rust-windows.yml")!.workflow as typeof workflow & { env: Record<string, string> };
    expect(windows.env.RUSTUP_AUTO_INSTALL).toBe("0");
    const bashProbe = "./scripts/ci/rust-windows-bash.ps1";
    for (const [id, commands] of [
        ["rust-windows-lib", [
            'bash scripts/ci/rust-windows-lib-part.sh "${{ matrix.mode }}" "${{ matrix.part }}"',
            'bash scripts/ci/rust-windows-lib-results.sh "${{ matrix.part }}"',
        ]],
        ["rust-windows-lib-probes", ["bash scripts/ci/rust-windows-lib-probes.sh"]],
    ] as const) {
        expect(windows.jobs[id]!.steps.map((step) => step.uses ?? step.run)).toEqual([
            "actions/checkout@v5", bashProbe, "python --version", "./.github/actions/wait-ci-artifact",
            'time python scripts/download-ci-artifact.py --artifact-id "$ARTIFACT_ID" --path ci-windows-rust-lib',
            ...commands, "actions/upload-artifact@v4",
        ]);
    }
    for (const [id, job] of Object.entries(windows.jobs)) {
        const probes = job.steps.filter((step) => step.run === bashProbe);
        expect(probes).toHaveLength(id === "rust-windows-lib-summary" ? 0 : 1);
        if (probes.length) expect(probes[0]).toMatchObject({
            name: "Identify Git Bash and MSYS executables", shell: "pwsh", "continue-on-error": true, "timeout-minutes": 1,
        });
    }
    expect(Object.entries(windows.jobs).flatMap(([id, job]) => job.steps
        .filter((step) => step.uses?.startsWith("taiki-e/install-action@"))
        .map(() => id))).toEqual(["rust-windows-lib-archive"]);
    const timingJob = windows.jobs["rust-windows-lib-timing"]!;
    expect(timingJob.needs).toContain("rust-windows-lib-archive");
    const timing = timingJob.steps;
    expect(timing.find((step) => step.name === "Locate x64 default lib archive")?.run)
        .toContain("no archive artifact for this commit: the x64 default producer did not finish");
    expect(timing.findIndex((step) => step.name === "Download lib archive")).toBeLessThan(
        timing.findIndex((step) => step.name === "Install native Rust toolchain"),
    );
});

test("Windows checks exactly one partition per test without recompiling library consumers", async () => {
    const script = (name: string) => Bun.file(resolve(root, `scripts/ci/rust-windows-${name}.sh`)).text();
    const [archive, common, part, probes, nonLib, results, timing] = await Promise.all([
        script("lib-archive"), script("lib-common"), script("lib-part"), script("lib-probes"), script("build-and-test"), script("lib-results"), script("lib-timing"),
    ]);
    expect(archive).toContain('libraries=(-p mc-base -p mc-db -p mc-ports -p mc-search -p mc-share -p mc-view -p mc-summary -p mc-dreamer -p mc-module --lib)');
    expect(archive).toContain('"$nextest" nextest archive --locked "${libraries[@]}"');
    expect(archive).toContain("sha256sum cargo-nextest.exe > cargo-nextest.sha256");
    expect(common).toContain("sha256sum --check archive.sha256 cargo-nextest.sha256");
    expect(common).not.toContain("rustup run");
    expect(common).toContain('"$nextest" nextest --version');
    expect(archive).toContain('--partition "hash:$part/$parts"');
    expect(archive).toContain('-E "$exclude_cargo"');
    expect(archive).toContain('filter=$(windows_lib_inventory --only-cargo-tests)');
    expect(archive).toContain('--cargo-junit "$logs/junit.xml"');
    expect(archive).toContain("rust-windows-lib-inventory.py");
    expect(part).toContain("verify_windows_lib_archive");
    expect(part).toContain("windows_lib_remove_compilers");
    expect(part).toContain('"$nextest" nextest run --archive-file');
    expect(part).toContain("--profile ci-windows --no-fail-fast --verbose");
    expect(part).toContain('--partition "hash:$part/$parts"');
    expect(part).toContain('-E "$exclude_cargo"');
    expect(part).not.toContain("cargo test");
    expect(results).toContain("scripts/check-nextest-inventory.py --junit");
    expect(probes).toContain('"$nextest" nextest list --archive-file');
    expect(probes).toContain("windows_lib_remove_compilers");
    expect(probes).not.toContain("cargo test");
    expect(probes.match(/^probe /gm)).toHaveLength(12);
    expect(probes.match(/^probe .* --ignored$/gm)).toHaveLength(2);
    // The durable crash-resume test runs in the library partitions under their nextest timeout.
    expect(probes).not.toContain("move_in::tests::crash_resume_at_every_transaction_boundary");
    expect(timing).toContain("verify_windows_lib_archive");
    expect(timing).toContain('"$nextest" nextest run --locked -p mc-base -p mc-db -p mc-ports -p mc-search -p mc-share -p mc-view -p mc-summary -p mc-dreamer -p mc-module --lib');
    expect(nonLib).toContain('--no-run --bin ck-mc "${integration_args[@]}"');
    expect(nonLib).not.toContain('"${features[@]}" -- --exact "$test_name"');
    expect(nonLib).toContain("test_module_binary integration-scenarios 10m --test scenarios");
    expect(nonLib).toContain("test_module_binary bin 3m --bin ck-mc");
    expect(nonLib).toContain("test_module_binary doc 5m --doc");
    expect(nonLib).toContain("for package in mc-mock-runner mc-tokenizer");
});

test("Windows inherits the unchanged Linux Nextest profile and enables timeout diagnosis", async () => {
    const config = Bun.TOML.parse(await Bun.file(resolve(root, ".config/nextest.toml")).text()) as { profile: Record<string, Record<string, unknown> & { overrides?: Record<string, unknown>[] }>; "test-groups": Record<string, unknown> };
    expect(Object.keys(config.profile).sort()).toEqual(["ci", "ci-harness-switch-zero-window", "ci-windows"]);
    expect(config.profile.ci).toEqual({ "fail-fast": false, retries: 0, junit: { path: "junit.xml" } });
    expect(config.profile["ci-harness-switch-zero-window"]).toEqual({ inherits: "ci", junit: { path: "junit.xml" } });
    const { overrides, ...windows } = config.profile["ci-windows"]!;
    expect(windows).toEqual({
        inherits: "ci", "status-level": "pass", "failure-output": "immediate-final", "success-output": "immediate",
        "slow-timeout": { period: "60s", "terminate-after": 10 },
    });
    expect(config["test-groups"]).toEqual({ "windows-durable": { "max-threads": 1 } });
    expect(overrides?.flatMap((override) => override["slow-timeout"] ?? [])).toEqual([25, 25, 26, 24, 13, 19]
        .map((minutes) => ({ period: "60s", "terminate-after": minutes })));
});

test("Rust module test lanes install and require the pinned NATS server", () => {
    for (const [id, testName] of [
        ["rust-mc-module-lib", "Run lib partition"],
        ["rust-mc-module-integration", "Test mc-module (integration, binary and doctest targets)"],
    ] as const) {
        const { steps } = workflow.jobs[id]!;
        const install = steps.findIndex((step) => step.name === "Install pinned nats-server");
        const tests = steps.findIndex((step) => step.name === testName);
        expect(install).toBeGreaterThan(-1);
        expect(tests).toBeGreaterThan(install);
        expect(steps[install]!.run).toStartWith("bash scripts/ci/install-nats-server.sh\n");
        expect(steps[install]!.run).toContain("sha256sum --check --strict");
        expect(steps[install]!.if).toBeUndefined();
        expect(steps[tests]!.env?.MC_REQUIRE_NATS_SERVER).toBe("1");
    }
});

test("unit matrices preserve both modes, package wrappers and Pi assertion isolation", () => {
    for (const id of ["unit-plugin", "unit-pi-plugin"]) {
        expect(workflow.jobs[id]!.strategy).toEqual({ "fail-fast": false, matrix: { mode: ["normal", "assertions"], shard: [0, 1, 2, 3] } });
    }
    expect(workflow.jobs["check-plugin"]!.needs).toEqual(["unit-plugin", "check-plugin-compat"]);
    expect(workflow.jobs["check-pi-plugin"]!.needs).toEqual(["unit-pi-plugin"]);
    const plugin = workflow.jobs["unit-plugin"]!.steps.map((step) => step.run).join("\n");
    const pi = workflow.jobs["unit-pi-plugin"]!.steps.map((step) => step.run).join("\n");
    expect(plugin).toContain("bun run --cwd packages/plugin test");
    expect(plugin).toContain("export MAGIC_CONTEXT_DEBUG_ASSERTIONS=1");
    expect(pi).toContain("MAGIC_CONTEXT_DEBUG_ASSERTIONS=1 bun run --cwd packages/pi-plugin test --parallel=1 --timeout=60000");
});

test("TS units run independently of the removed Rust transform oracle", () => {
    for (const id of ["unit-plugin", "unit-pi-plugin"]) {
        const steps = workflow.jobs[id]!.steps;
        expect(steps.some((step) => step.uses === "./.github/actions/restore-ci-dists")).toBe(true);
        expect(steps.some((step) => step.uses?.includes("oracle"))).toBe(false);
        expect(steps.map((step) => step.run ?? "").join("\n")).not.toContain("cargo ");
    }
    const producer = workflow.jobs["rust-lib-archive"]!;
    expect(producer.steps.filter((step) => step.uses === "actions/upload-artifact@v4").map((step) => step.with!.name)).toEqual([
        "rust-lib-${{ github.sha }}-${{ github.run_attempt }}",
    ]);
});

test("standalone differential jobs fetch the shared pinned base before tests", () => {
    expect(differentialBase).toMatch(/^[0-9a-f]{40}$/);
    for (const id of ["unit-plugin"]) {
        const steps = workflow.jobs[id]!.steps;
        const fetch = steps.findIndex((step) => step.name === "Fetch pinned standalone differential base");
        expect(fetch).toBeGreaterThan(0);
        expect(steps[fetch]!.run).toBe(
            'git fetch --no-tags --depth=1 origin "$(grep -v \'^#\' .github/standalone-differential-base)"',
        );
        const test = steps.findIndex((step) => step.run && (/bun run --cwd packages\/plugin test|cargo test --locked -p mc-module --test/.test(step.run)));
        expect(test).toBeGreaterThan(fetch);
    }
});

test("CI and release cover the shipped module, scenarios, mock runner and real daemon wire", async () => {
    const integrationScript = "scripts/ci/rust-mc-module-integration-test-mc-module-integration-binary-and-doctest-targets.sh";
    const remainingScript = "scripts/ci/rust-workspace-crates-test-the-remaining-workspace-crates.sh";
    expect(workflow.jobs["rust-mc-module-integration"]!.steps.some((step) => step.run?.includes(integrationScript))).toBe(true);
    expect(workflow.jobs["rust-mc-module-integration"]!.steps.some((step) => step.run === "bash scripts/wire-gate.sh")).toBe(true);
    expect(workflow.jobs["rust-workspace-crates"]!.steps.some((step) => step.run?.includes(remainingScript))).toBe(true);
    expect(await Bun.file(resolve(root, remainingScript)).text()).toContain("cargo test --locked --workspace --exclude mc-base --exclude mc-db --exclude mc-ports --exclude mc-search --exclude mc-share --exclude mc-view --exclude mc-summary --exclude mc-dreamer --exclude mc-module --features mc-share-nats/test-support --no-fail-fast");
    const wire = await Bun.file(resolve(root, "scripts/wire-gate.sh")).text();
    expect(wire).toContain("cargo build --locked -p mc-mock-runner --bin ck-mock-runner");
    expect(wire).toContain("--test wire --no-fail-fast -- --ignored");
    expect(wire).toContain("--skip rehearsal_a_head_on_a_real_store");
    const release = releaseWorkflow.jobs["rust-module"]!;
    const commands = release.steps.map((step) => step.run ?? "").join("\n");
    expect(commands).toContain("cargo test --locked -p mc-base -p mc-db -p mc-ports -p mc-search -p mc-share -p mc-view -p mc-summary -p mc-dreamer -p mc-module --lib --no-fail-fast");
    expect(commands).toContain(integrationScript);
    expect(commands).toContain(remainingScript);
    expect(commands).toContain("bash scripts/wire-gate.sh");
    expect(commands).toContain("scripts/ci/rust-clippy-clippy-including-integration-targets.sh");
    for (const id of ["publish-npm", "publish-npm-pi", "publish-npm-cli"]) {
        expect(releaseWorkflow.jobs[id]!.needs).toContain("rust-module");
        expect(releaseWorkflow.jobs[id]!.if).toContain("needs.rust-module.result == 'success'");
    }
    for (const document of [workflow, releaseWorkflow]) {
        for (const id of ["e2e-rust-hermetic-build", "e2e-rust-hermetic", "rust-mc-module-parity"]) {
            expect(document.jobs[id]).toBeUndefined();
            for (const job of Object.values(document.jobs)) expect(job.needs ?? []).not.toContain(id);
        }
    }
});

test("raw replay review stays retired with the TypeScript full-array Rust transform", async () => {
    // Its witnesses were plugin review tests of the deleted full-array transform.
    // A job that still pointed at them could only fail with "matched 0 tests".
    expect(workflow.jobs["rust-raw-replay-review"]).toBeUndefined();
    expect(workflow.jobs["ci-summary"]!.needs).not.toContain("rust-raw-replay-review");
    const text = await Bun.file(resolve(root, ".github/workflows/ci.yml")).text();
    expect(text).toContain("Rust (raw replay review) is retired.");
    for (const path of [
        "packages/plugin/review-tests/rust-cache-review.test.ts",
        "packages/plugin/review-tests/rust-cache-r2.test.ts",
        "packages/plugin/review-tests/rust-cache-restart.test.ts",
        "packages/plugin/src/hooks/magic-context/rust-mode-transform.ts",
    ]) {
        expect(await Bun.file(resolve(root, path)).exists()).toBe(false);
    }
    for (const step of Object.values(workflow.jobs).flatMap((job) => job.steps ?? [])) {
        expect(step.run ?? "").not.toContain("test-rust-raw-replay.sh");
    }
});
