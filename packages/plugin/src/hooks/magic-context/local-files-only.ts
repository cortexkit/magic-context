/**
 * A hidden run reads text nobody checked, and nobody watches it, so its tools
 * stay on this computer. Some of its read-only tools also accept addresses:
 * AFT's `aft_outline` and `aft_zoom` take web pages, and AFT's and Oh My Pi's
 * `read` take addresses such as `issue://12`.
 */
export const LOCAL_FILES_ONLY_REFUSAL =
    "Not executed: this task reads only local files. Use a path inside the project.";

/** Tools whose targets can sit anywhere in their arguments. */
const ANY_ARGUMENT_TOOLS = new Set(["aft_outline", "aft_zoom"]);

/**
 * Tools checked only in the arguments that name a place. Their query or pattern
 * is text to look for and may well contain an address. `find` and `ls` are Pi's
 * names for the same kind of lookup.
 */
const PATH_ARGUMENTS: Record<string, readonly string[]> = {
    read: ["path", "filePath", "file_path"],
    aft_search: ["path"],
    grep: ["path"],
    glob: ["path"],
    find: ["path"],
    ls: ["path"],
};

/** Real arguments nest three or four levels; anything deeper is not looked at and not run. */
const MAX_DEPTH = 8;

// Two letters at least, so a Windows drive (`C:/x`, `c://x`) is not a scheme.
const SCHEME = /^[a-z][a-z0-9+.-]+:\/\//i;
// `urn:` names a resource of a connected MCP server in Oh My Pi's `read`.
const SCHEME_WITHOUT_SLASHES = /^(?:https?|data|javascript|urn):/i;
// Oh My Pi's `read` fetches `www.example.com` from the web. The second dot keeps
// a file such as `www.conf` readable.
const WEB_HOST = /^www\.[^\\/.]+\.[^\\/]/i;
// `//host/…` and `\\server\share`, with either slash because Windows accepts both.
const NETWORK_PATH = /^[\\/]{2}[^\\/\s]/;
// `\\?\C:\x` is only a longer spelling of a drive path.
const LONG_DRIVE_PATH = /^[\\/]{2}\?[\\/][a-z]:/i;

function isRemoteAddress(value: string): boolean {
    // URL parsers skip tabs and line breaks. Oh My Pi drops quotes around a path
    // and a stray `@` or `:` in front of it.
    const address = value.replace(/[\t\r\n]/g, "").replace(/^[\s"@:]+/, "");
    if ([SCHEME, SCHEME_WITHOUT_SLASHES, WEB_HOST].some((form) => form.test(address))) return true;
    return NETWORK_PATH.test(address) && !LONG_DRIVE_PATH.test(address);
}

/** A list or object some models send as JSON text, which the host or the tool parses later. */
function parsedJsonText(value: string): unknown {
    if (!/^\s*[[{]/.test(value)) return undefined;
    try {
        return JSON.parse(value);
    } catch {
        return undefined;
    }
}

function namesRemoteAddress(value: unknown, depth = 0): boolean {
    if (depth > MAX_DEPTH) return true;
    if (typeof value === "string") {
        if (isRemoteAddress(value)) return true;
        const parsed = parsedJsonText(value);
        return parsed !== undefined && namesRemoteAddress(parsed, depth + 1);
    }
    if (value === null || typeof value !== "object") return false;
    return Object.values(value).some((item) => namesRemoteAddress(item, depth + 1));
}

/** Oh My Pi reads one path argument as a list, separated by semicolons, commas or white space. */
function pathAndItsParts(value: unknown): unknown {
    return typeof value === "string" ? [value, ...value.split(/[;,\s]+/)] : value;
}

/** Why a hidden run's tool call must not run, or undefined when it names only local files. */
export function remoteAddressRefusal(tool: string, args: unknown): string | undefined {
    const input = typeof args === "string" ? parsedJsonText(args) : args;
    if (input === null || typeof input !== "object") return undefined;
    let targets: unknown;
    if (ANY_ARGUMENT_TOOLS.has(tool)) targets = input;
    else if (Object.hasOwn(PATH_ARGUMENTS, tool))
        targets = PATH_ARGUMENTS[tool]?.map((name) =>
            pathAndItsParts((input as Record<string, unknown>)[name]),
        );
    return namesRemoteAddress(targets) ? LOCAL_FILES_ONLY_REFUSAL : undefined;
}
