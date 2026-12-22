import { readOpenCode2BackgroundCompaction } from "@magic-context/core/shared/conflict-detector";
import { projectOpenCodeConfigPaths } from "@magic-context/core/shared/conflict-fixer";
import { setJsoncValue } from "@magic-context/core/shared/jsonc-edit";
import { writeFileAtomic } from "../lib/atomic-write";
import { readJsoncConfig, readJsoncTextForEdit } from "../lib/jsonc-config";
import {
    disableCompactionSettings,
    openCodeConfigFilePaths,
    readOpenCodeConfigFiles,
    writeChangedOpenCodeConfigFiles,
} from "../lib/opencode-config-files";
import { detectConfigPaths } from "../lib/paths";
import { compareSemverPrecedence } from "./doctor-opencode2-cache";

interface BackgroundCompactionSink {
    warn(message: string): void;
    wrote(message: string): void;
    info(message: string): void;
}

export function checkOpenCodeBackgroundCompaction(
    directory: string,
    hostVersion: string | null,
    options: { compactionEnabled: boolean; fix?: boolean },
    sink: BackgroundCompactionSink,
): void {
    if (!options.compactionEnabled || !hostVersion) return;
    const comparison = compareSemverPrecedence(hostVersion, "2.3.1");
    if (comparison === null || comparison < 0) return;

    const before = readOpenCode2BackgroundCompaction(directory);
    if (!before.enabled) return;
    sink.warn(
        "OpenCode prepares compactions before you ask for them (compaction.background). If /compact uses a prepared answer, Magic Context does not shrink the next request. Run doctor --fix to turn off background compaction.",
    );
    if (!options.fix) return;

    const wrote = (path: string) => sink.wrote(`Set compaction.background: false in ${path}`);
    const failed = (path: string, error: unknown) =>
        sink.warn(`Could not set compaction.background in ${path}: ${String(error)}`);

    const { configDir, opencodeConfig } = detectConfigPaths();
    const { files, unreadable } = readOpenCodeConfigFiles(openCodeConfigFilePaths(configDir));
    if (unreadable.length > 0) {
        for (const { path, error } of unreadable) failed(path, error);
    } else {
        try {
            if (files.length === 0) {
                writeFileAtomic(
                    opencodeConfig,
                    '{\n  "compaction": {\n    "background": false\n  }\n}\n',
                );
                wrote(opencodeConfig);
            } else {
                const next = disableCompactionSettings(files, ["background"]);
                for (const path of writeChangedOpenCodeConfigFiles(files, next)) wrote(path);
            }
        } catch (error) {
            failed(opencodeConfig, error);
        }
    }

    // Project files only lose a setting of their own; one without it inherits the
    // global value.
    for (const path of projectOpenCodeConfigPaths(directory)) {
        try {
            const config = readJsoncConfig(path);
            if (config.kind === "parse-error") throw config.error;
            if (config.kind === "missing") continue;
            const block = config.value.compaction as { background?: unknown } | null | undefined;
            const background = typeof block === "object" ? block?.background : undefined;
            if (background === undefined || background === false) continue;
            const { bom, text } = readJsoncTextForEdit(path);
            writeFileAtomic(path, bom + setJsoncValue(text, ["compaction", "background"], false));
            wrote(path);
        } catch (error) {
            failed(path, error);
        }
    }

    const after = readOpenCode2BackgroundCompaction(directory);
    const unchecked = [
        ...after.unreadable,
        ...(process.env.OPENCODE_CONFIG_CONTENT ? ["the OPENCODE_CONFIG_CONTENT layer"] : []),
    ];
    if (after.enabled || unchecked.length) {
        const sources = [
            ...(after.enabled ? [after.backgroundSource ?? "OpenCode's default"] : []),
            ...unchecked,
        ];
        sink.warn(
            `Background compaction may still be enabled. Check compaction.background in: ${[...new Set(sources)].join(", ")}.`,
        );
    } else {
        sink.info(
            "Background compaction is disabled in the config files doctor could check. Remote, organization, or managed OpenCode settings may override them.",
        );
    }
    sink.info("No OpenCode restart is needed for changes to compaction.background.");
}
