import { existsSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import {
    getOpenCodeConfigDirs,
    getOpenCodeEnvConfigDir,
    getOpenCodeGlobalConfigDir,
} from "./opencode-config-dir";
import type { OpenCodeHostGeneration } from "./opencode-db-path";

/** OpenCode 1 loads plugins in its server and in its terminal interface, from separate files. */
export type OpenCodeSide = "server" | "tui";

export interface OpenCodeConfigFilesOptions {
    /** The project folder. */
    directory: string;
    hostGeneration: OpenCodeHostGeneration;
    /** `opencode.json(c)` for the server (default), `tui.json(c)` for the terminal interface. */
    side?: OpenCodeSide;
    /**
     * Also list the folders above the project folder, as OpenCode does. The
     * server side stops at `worktree`; without it, at the nearest folder that
     * has a `.git`. The terminal interface goes up to the file system root.
     */
    searchAbove?: { worktree?: string };
}

function nearestGitRoot(directory: string): string | undefined {
    for (let current = directory; ; current = dirname(current)) {
        if (existsSync(join(current, ".git"))) return current;
        if (dirname(current) === current) return undefined;
    }
}

/** The project folder and, on request, the folders above it. Nearest first. */
function projectFolders(options: OpenCodeConfigFilesOptions): string[] {
    if (!options.searchAbove) return [options.directory];
    const start = resolve(options.directory);
    const top =
        options.side === "tui"
            ? undefined
            : (options.searchAbove.worktree ?? nearestGitRoot(start));
    const folders = [start];
    for (let current = start; current !== top; ) {
        const parent = dirname(current);
        if (parent === current) break;
        folders.push(parent);
        current = parent;
    }
    return folders;
}

/**
 * Every config file OpenCode reads for this project, ordered from LOWEST to
 * HIGHEST precedence. The files may be missing, and one file can be listed
 * twice: OpenCode then merges it twice, and its last position decides.
 *
 * OpenCode 1.18.30 (`Config.loadInstanceState`, and `TuiConfig.loadState` for
 * the terminal interface) uses:
 *
 *   1. `$XDG_CONFIG_HOME/opencode/` — `config.json` (server only), then `.json`, `.jsonc`
 *   2. `$OPENCODE_CONFIG` or `$OPENCODE_TUI_CONFIG` — the explicit single-file override
 *   3. the project's own files, from the topmost folder down to the project folder
 *   4. `.opencode/` directories, from the project folder UP, so the topmost one wins
 *   5. `~/.opencode/` and `$OPENCODE_CONFIG_DIR` (see getOpenCodeConfigDirs)
 *
 * OpenCode 2.x orders the corresponding groups as well-known, global
 * supplementary, explicit, direct, then project supplementary. See
 * `packages/core/src/config.ts:220-236` at 7e70f7e1ab. Consequently project
 * `.opencode` files outrank global supplementary directories only on v2.
 *
 * Remote, org, managed-enterprise, and content layers are NOT readable from
 * here. That is why an empty result is inconclusive rather than the host
 * default.
 */
export function listOpenCodeConfigFiles(options: OpenCodeConfigFilesOptions): string[] {
    const { hostGeneration } = options;
    const isTui = options.side === "tui";
    const name = isTui ? "tui" : "opencode";
    const filesIn = (dir: string) => [join(dir, `${name}.json`), join(dir, `${name}.jsonc`)];

    const globalDir = getOpenCodeGlobalConfigDir();
    const wellKnown = [...(isTui ? [] : [join(globalDir, "config.json")]), ...filesIn(globalDir)];
    const globalSupplementary = getOpenCodeConfigDirs().filter((dir) => dir !== globalDir);
    const explicitConfig = (
        isTui ? process.env.OPENCODE_TUI_CONFIG : process.env.OPENCODE_CONFIG
    )?.trim();
    const explicit = explicitConfig ? [explicitConfig] : [];
    // OpenCode 1 can ignore project config files and .opencode directories.
    // If config.get() times out during bootstrap, compaction detection falls
    // back here and must not read settings from those host-disabled files.
    const disableProjectConfig = process.env.OPENCODE_DISABLE_PROJECT_CONFIG?.toLowerCase();
    const skipProject =
        hostGeneration === "v1" &&
        (disableProjectConfig === "true" || disableProjectConfig === "1");
    const folders = skipProject ? [] : projectFolders(options);
    const direct = [...folders].reverse().flatMap(filesIn);
    const projectSupplementary = folders.map((dir) => join(dir, ".opencode"));

    if (hostGeneration === "v2") {
        return [
            ...wellKnown,
            ...globalSupplementary.flatMap(filesIn),
            ...explicit,
            ...direct,
            ...projectSupplementary.flatMap(filesIn),
        ];
    }
    // OpenCode 1 lists each directory once, at its first position. The global
    // one belongs to that list only when OPENCODE_CONFIG_DIR names it, and then
    // its files are merged a second time, after the project's.
    const directories = new Set([
        ...(getOpenCodeEnvConfigDir() === globalDir ? [globalDir] : []),
        ...projectSupplementary,
        ...globalSupplementary,
    ]);
    return [...wellKnown, ...explicit, ...direct, ...[...directories].flatMap(filesIn)];
}
