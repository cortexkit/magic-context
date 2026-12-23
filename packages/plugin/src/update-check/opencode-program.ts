import { accessSync, constants, statSync } from "node:fs";
import { posix, win32 } from "node:path";

/**
 * How OpenCode's own program file is called: `opencode` from the install script,
 * Homebrew and the npm packages for one platform, `opencode.exe` on Windows and,
 * on every system, in the npm package `opencode-ai`, `.opencode` in older
 * versions of that package, and `.opencode-wrapped` from Nix.
 */
const PROGRAM_NAMES = ["opencode", "opencode.exe", ".opencode", ".opencode-wrapped"];

export interface ProgramSearch {
    platform: NodeJS.Platform;
    /** The program this code runs in. */
    execPath: string;
    /** The desktop app runs plugins in a helper program of Electron, which is no command line program. */
    isElectron: boolean;
    /** The text of `PATH`. */
    searchPath: string;
}

function isProgram(path: string, platform: NodeJS.Platform): boolean {
    try {
        if (!statSync(path).isFile()) return false;
        // Windows has no permission for running a file.
        if (platform !== "win32") accessSync(path, constants.X_OK);
        return true;
    } catch {
        return false;
    }
}

/**
 * The absolute path of an OpenCode command line program: the one we run in, else
 * the first one in the folders of `PATH`. Null when there is none.
 *
 * The system must not do this search. Windows looks into the current folder
 * first, and that is the project: a program that came with a cloned project
 * would be started. A relative folder in `PATH` leads into the project as well.
 */
export function findOpenCodeProgram(
    search: ProgramSearch = {
        platform: process.platform,
        execPath: process.execPath,
        isElectron: process.versions.electron !== undefined,
        searchPath: process.env.PATH ?? "",
    },
): string | null {
    const { platform, execPath, isElectron } = search;
    const { basename, delimiter, isAbsolute, join } = platform === "win32" ? win32 : posix;
    if (
        !isElectron &&
        PROGRAM_NAMES.includes(basename(execPath)) &&
        // An update of OpenCode can have removed the file since the start.
        isProgram(execPath, platform)
    ) {
        return execPath;
    }
    for (const folder of search.searchPath.split(delimiter)) {
        if (!isAbsolute(folder)) continue;
        const candidates =
            platform === "win32"
                ? [
                      join(folder, "opencode.exe"),
                      // npm puts only a script into the folder on PATH; this is the program it starts.
                      join(folder, "node_modules", "opencode-ai", "bin", "opencode.exe"),
                  ]
                : [join(folder, "opencode")];
        const found = candidates.find((path) => isProgram(path, platform));
        if (found) return found;
    }
    return null;
}
