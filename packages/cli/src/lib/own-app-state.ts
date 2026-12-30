import { getOpenCodeConfigDir } from "@magic-context/core/shared/opencode-config-dir";
import { openCodeHostGenerationFromVersion } from "@magic-context/core/shared/opencode-db-path";
import {
    type OwnApp,
    type OwnAppState,
    ownAppRecord,
} from "@magic-context/core/shared/own-app-record";
import type { HarnessKind } from "../adapters/types";
import { detectOpenCode } from "./opencode-detect";
import { getOpenCodeVersion } from "./opencode-helpers";
import { getPiAgentConfigDir } from "./paths";

type Info = (line: string) => void;

export function readCliOwnAppState(app: OwnApp): OwnAppState {
    return ownAppRecord({
        app,
        configDir: app === "opencode2" ? getOpenCodeConfigDir() : getPiAgentConfigDir(),
    });
}

/**
 * Whether CortexKit's Setup is moving somebody's data right now. It reads the
 * shared database and the apps' settings meanwhile, so no command may touch them.
 */
export function stopsForMove(info: Info): boolean {
    const app = (["opencode2", "pi"] as const).find((app) => readCliOwnAppState(app) === "moving");
    if (!app) return false;
    info(`${label(app)} CortexKit Setup state: moving`);
    info("Setup is moving your data to the new CortexKit plugin. Nothing was checked or changed.");
    info("Run this command again when Setup is done.");
    return true;
}

/**
 * Whether CortexKit looks after Magic Context in this app. Its settings,
 * caches and plugin entries are then none of this program's business.
 */
export function leavesToCortexKit(kind: HarnessKind, info: Info): boolean {
    if (kind === "omp") return false;
    const app = kind === "opencode" ? "opencode2" : "pi";
    const state = readCliOwnAppState(app);
    if (state === "none") return false;
    // OpenCode 1 keeps this plugin, also beside an OpenCode 2 that shares its settings.
    if (app === "opencode2" && isOpenCode1()) return false;
    info(`${label(app)} CortexKit Setup state: ${state}`);
    info(
        `CortexKit looks after Magic Context in ${label(app)}, so nothing was checked or changed there. \`ck doctor\` checks it.`,
    );
    return true;
}

function label(app: OwnApp): string {
    return app === "opencode2" ? "OpenCode 2" : "Pi";
}

function isOpenCode1(): boolean {
    const detected = detectOpenCode();
    if (detected.kind !== "cli") return false;
    const version = getOpenCodeVersion(detected.binary);
    return !!version && openCodeHostGenerationFromVersion(version) === "v1";
}
