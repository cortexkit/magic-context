import { getOpenCodeConfigDir } from "@magic-context/core/shared/opencode-config-dir";
import {
    type OwnApp,
    type OwnAppState,
    ownAppRecord,
} from "@magic-context/core/shared/own-app-record";
import { getPiAgentConfigDir } from "./paths";

export function readCliOwnAppState(app: OwnApp, configDir?: string): OwnAppState {
    return ownAppRecord({
        app,
        configDir:
            configDir ?? (app === "opencode2" ? getOpenCodeConfigDir() : getPiAgentConfigDir()),
    });
}

export function reportOwnAppState(
    app: OwnApp,
    state: OwnAppState,
    info: (line: string) => void,
): void {
    if (state !== "none") {
        info(`${app === "opencode2" ? "OpenCode 2" : "Pi"} CortexKit Setup state: ${state}`);
    }
}
