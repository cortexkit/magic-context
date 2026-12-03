import { readFileSync, realpathSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, isAbsolute, join, relative, resolve, sep } from "node:path";
import { envFirstHomeDir } from "./paths";
import { PI_MAGIC_CONTEXT_PACKAGE_NAME } from "./pi-package-entry";

const TOKENIZER = "ai-tokenizer";
const CLAUDE_EXPORT = "./encoding/claude";

interface ProbeOptions {
    cwd: string;
    executablePath: string | undefined;
    harness: "pi" | "omp";
}

function realFile(path: string): string | undefined {
    try {
        const real = realpathSync(path);
        return statSync(real).isFile() ? real : undefined;
    } catch {
        return undefined;
    }
}

function installedPackageRoots(entry: string, options: ProbeOptions): Set<string> {
    const home = envFirstHomeDir();
    const roots = new Set<string>();
    const probe = (dir: string) => {
        for (const plugin of ["@cortexkit/opencode-magic-context", PI_MAGIC_CONTEXT_PACKAGE_NAME])
            roots.add(join(dir, "node_modules", plugin, "node_modules", TOKENIZER));
        roots.add(join(dir, "node_modules", TOKENIZER));
    };
    const ancestors = (dir: string): void => {
        for (let parent = dirname(dir); parent !== dir; dir = parent, parent = dirname(dir))
            roots.add(join(dir, "node_modules", TOKENIZER));
        roots.add(join(dir, "node_modules", TOKENIZER));
    };
    // Match tokenizerPackageRoots in read-session-formatting.ts. Doctor runs in the CLI,
    // not in the host; use the detected executable as a proxy for the host's argv path.
    probe(options.cwd);
    probe(join(process.env.XDG_CACHE_HOME ?? join(home, ".cache"), "opencode"));
    ancestors(options.executablePath ? dirname(resolve(options.executablePath)) : options.cwd);
    ancestors(dirname(entry));
    probe(join(home, ".omp", "plugins"));
    return roots;
}

function importTarget(value: unknown): string | undefined {
    if (typeof value === "string") return value;
    if (!value || typeof value !== "object") return undefined;
    const conditions = value as { import?: unknown; default?: unknown };
    return importTarget(conditions.import) ?? importTarget(conditions.default);
}

function hasInstalledTokenizer(entry: string, options: ProbeOptions): boolean {
    for (const root of installedPackageRoots(entry, options)) {
        try {
            const pkg = JSON.parse(readFileSync(join(root, "package.json"), "utf8")) as {
                exports?: Record<string, unknown>;
                module?: unknown;
                main?: unknown;
            };
            const main =
                importTarget(pkg.exports?.["."]) ??
                (typeof pkg.module === "string" ? pkg.module : undefined) ??
                (typeof pkg.main === "string" ? pkg.main : undefined);
            const claude = importTarget(pkg.exports?.[CLAUDE_EXPORT]);
            if (main && claude && realFile(join(root, main)) && realFile(join(root, claude)))
                return true;
        } catch {
            // Missing or malformed packages do not stop the search of other install roots.
        }
    }
    return false;
}

function installedEntries(dir: string, harness: ProbeOptions["harness"]): string[] {
    try {
        const pkg = JSON.parse(readFileSync(join(dir, "package.json"), "utf8")) as {
            main?: unknown;
            pi?: { extensions?: unknown };
            omp?: { extensions?: unknown };
        };
        const entries =
            harness === "omp" && Array.isArray(pkg.omp?.extensions)
                ? pkg.omp.extensions
                : pkg.pi?.extensions;
        return (Array.isArray(entries) ? entries : [pkg.main]).flatMap((entry) => {
            if (typeof entry !== "string") return [];
            const real = realFile(resolve(dir, entry));
            return real ? [real] : [];
        });
    } catch {
        return [];
    }
}

export function findPiTokenizerIssues(pluginDirs: readonly string[], options: ProbeOptions) {
    const findings: { status: "info" | "warn"; message: string; issueMessage: string }[] = [];
    const checked = new Set<string>();
    for (const dir of pluginDirs) {
        let pluginRoot: string;
        try {
            pluginRoot = realpathSync(dir);
        } catch {
            continue;
        }
        for (const entry of installedEntries(pluginRoot, options.harness)) {
            if (checked.has(entry)) continue;
            checked.add(entry);
            // Resolve without running either module. The CLI can check reachability,
            // but cannot tell whether the host will actually load or use the tokenizer.
            try {
                const requireFromEntry = createRequire(entry);
                requireFromEntry.resolve(`${TOKENIZER}/${CLAUDE_EXPORT.slice(2)}`);
                requireFromEntry.resolve(TOKENIZER);
                continue;
            } catch {
                // Look for both file targets the async preload can import by absolute path.
            }
            const headline = "Exact tokenizer is not reachable";
            if (hasInstalledTokenizer(entry, options)) {
                const detail =
                    "by synchronous resolution. The installed package can be used if preload runs before the first token count.";
                findings.push({
                    status: "info",
                    message: `${headline} from ${entry} ${detail}`,
                    issueMessage: `${headline} ${detail}`,
                });
            } else {
                const within = relative(pluginRoot, entry);
                const installDir =
                    isAbsolute(within) || within.startsWith(`..${sep}`)
                        ? dirname(entry)
                        : pluginRoot;
                const detail = "Token counts are approximate in this install.";
                findings.push({
                    status: "warn",
                    message: `${headline} from ${entry}. ${detail} Install the plugin's dependencies in ${installDir}.`,
                    issueMessage: `${headline} from the installed plugin entry. ${detail} Install the plugin's dependencies in its folder.`,
                });
            }
        }
    }
    return findings;
}
