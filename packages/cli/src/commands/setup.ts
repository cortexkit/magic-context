/**
 * Unified `setup` command.
 *
 * Resolves the harness target via `--harness` flag or auto-detection
 * (`resolveAdaptersForCommand`), then dispatches to the per-harness
 * setup flows instead of collapsing them into one generic flow: OpenCode has
 * DCP/OMO conflicts, while Pi and OMP share the extension runtime but differ in
 * installation and native context/memory conflict handling.
 */
import { openCodeHostGenerationFromVersion } from "@magic-context/core/shared/opencode-db-path";
import type { HarnessAdapter } from "../adapters/types";
import { commandTokens, findOption } from "../lib/cli-options";
import { offerDashboardInstall } from "../lib/dashboard-install";
import { resolveAdaptersForCommand } from "../lib/harness-select";
import { detectOpenCode } from "../lib/opencode-detect";
import { getOpenCodeVersion } from "../lib/opencode-helpers";
import { readCliOwnAppState, reportOwnAppState } from "../lib/own-app-state";
import { intro, log, note, outro } from "../lib/prompts";
import { runDoctorStoreInit } from "./doctor-store";
import { runSetup as runOmpSetup } from "./setup-omp";
import { runSetup as runOpenCodeSetup } from "./setup-opencode";
import { runSetup as runPiSetup } from "./setup-pi";

export async function runSetup(argv: string[]): Promise<number> {
    const options = commandTokens("setup", argv);
    const dryRun = Boolean(findOption(options, "--dry-run"));
    intro(dryRun ? "Magic Context setup (dry run)" : "Magic Context setup");

    let adapters: HarnessAdapter[];
    try {
        adapters = await resolveAdaptersForCommand(argv, {
            // Both harness wizards write the same Magic Context config. Keep setup
            // single-target until shared choices are collected once and registration
            // is split into harness-specific phases.
            allowMulti: false,
            verb: "setup",
        });
    } catch (error) {
        log.error(error instanceof Error ? error.message : String(error));
        outro("Setup stopped — correct the command arguments and try again.");
        return 1;
    }

    // Setup can only configure one harness. If it is owned by CortexKit, do
    // not initialize the old store or tell the user to reload the old entry.
    const target = adapters[0]?.kind;
    if (target === "opencode" || target === "pi") {
        const app = target === "opencode" ? "opencode2" : "pi";
        const ownership = readCliOwnAppState(app);
        if (ownership !== "none" && (app === "pi" || !isOpenCode1())) {
            reportOwnAppState(app, ownership, log.info);
            return 0;
        }
    }

    if (!dryRun && runDoctorStoreInit(log.info) !== 0) {
        outro("Setup stopped — shared store initialization failed.");
        return 1;
    }

    if (adapters.length === 0) {
        outro("No harness selected. Nothing to do.");
        return 0;
    }

    let anyFailure = false;
    for (const adapter of adapters) {
        log.step(`Configuring ${adapter.displayName} (${adapter.pluginPackageName})…`);

        // Each harness owns its no-host flow. In particular, an explicit OpenCode
        // setup can continue for a Desktop or not-yet-installed host.
        const code = await dispatchSetup(adapter, dryRun);
        if (code !== 0) {
            anyFailure = true;
            continue;
        }
        if (!dryRun) {
            printNextSteps(adapter);
        }
    }

    if (anyFailure) {
        outro("Setup finished with warnings — see above.");
        return 1;
    }
    // Offered only after every harness was set up. The offer handles its own
    // failures, so it cannot change the exit code below.
    if (!dryRun) await offerDashboardInstall(argv);
    outro(dryRun ? "Dry run done — no changes were made." : "Done.");
    return 0;
}

function isOpenCode1(): boolean {
    const detected = detectOpenCode();
    if (detected.kind !== "cli") return false;
    const version = getOpenCodeVersion(detected.binary);
    return !!version && openCodeHostGenerationFromVersion(version) === "v1";
}

async function dispatchSetup(adapter: HarnessAdapter, dryRun: boolean): Promise<number> {
    switch (adapter.kind) {
        case "opencode":
            return runOpenCodeSetup(dryRun);
        case "pi":
            return runPiSetup({ dryRun });
        case "omp":
            return runOmpSetup({ dryRun });
    }
}

function printNextSteps(adapter: HarnessAdapter): void {
    if (adapter.kind === "opencode") {
        note(
            [
                "Restart OpenCode (or reload your session) so the plugin loads.",
                "Verify with: npx @cortexkit/magic-context@latest doctor",
            ].join("\n"),
            "Next steps",
        );
        return;
    }
    if (adapter.kind === "pi") {
        note(
            [
                "Restart your Pi session so the extension registers.",
                "Verify with: npx @cortexkit/magic-context@latest doctor --harness pi",
            ].join("\n"),
            "Next steps",
        );
    }
    if (adapter.kind === "omp") {
        note(
            [
                "Restart OMP (or run /reload-plugins) so Magic Context registers.",
                "Verify with: npx @cortexkit/magic-context@latest doctor --harness omp",
            ].join("\n"),
            "Next steps",
        );
    }
}
