import { isCompactionEnabled } from "../config/agent-disable";
import { type ConflictResult, detectConflicts } from "./conflict-detector";
import { MAGIC_CONTEXT_DOCTOR_COMMAND } from "./doctor-command";

/**
 * Whether another context manager is configured for an OpenCode 2 project,
 * which turns Magic Context off there.
 *
 * The server's setup and the OpenCode 2 terminal UI both decide through this
 * one function, each with the plugin config it loaded for the same directory,
 * so the terminal shows exactly the reasons the server acted on. A change to
 * what counts as a conflict therefore reaches both at once.
 */
export function detectOpenCode2Conflicts(
    directory: string,
    config: Parameters<typeof isCompactionEnabled>[0],
): ConflictResult {
    return detectConflicts(directory, {
        compactionEnabled: isCompactionEnabled(config),
        hostGeneration: "v2",
    });
}

export interface OpenCode2ConflictNotice {
    /** Title of the terminal UI's alert dialog. */
    title: string;
    /** Body of the terminal UI's alert dialog. */
    message: string;
    /** Text the sidebar shows in place of the Magic Context panel. */
    sidebar: string;
}

/**
 * What the OpenCode 2 terminal UI tells a person when Magic Context is off
 * because of a conflict: every reason, that OpenCode keeps working without
 * Magic Context, and the command that checks and repairs the configuration.
 */
export function formatOpenCode2ConflictNotice(
    result: Pick<ConflictResult, "reasons">,
): OpenCode2ConflictNotice {
    const reasons = result.reasons.map((reason) => `• ${reason}`);
    return {
        title: "⚠️ Magic Context Disabled",
        message: [
            "Magic Context turned itself off for this project because another context manager is configured:",
            "",
            ...reasons,
            "",
            "OpenCode keeps working without Magic Context. To check and fix the configuration, run:",
            MAGIC_CONTEXT_DOCTOR_COMMAND,
            "then restart OpenCode.",
        ].join("\n"),
        sidebar: ["Magic Context · off", ...reasons, `Fix: ${MAGIC_CONTEXT_DOCTOR_COMMAND}`].join(
            "\n",
        ),
    };
}
