import * as nodeCrypto from "node:crypto";
import { existsSync, readFileSync, realpathSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import { homedir } from "node:os";
import { dirname, join, resolve, sep } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { countWithTokenSidecar } from "../../features/magic-context/token-count-sidecar";
import { COMMIT_VERB_PATTERN, createCommitHashExtractPattern } from "../../shared/commit-detection";
import { OMO_INTERNAL_INITIATOR_MARKER } from "../../shared/internal-initiator-marker";
import { log } from "../../shared/logger";
import { isSystemDirective, removeSystemReminders } from "../../shared/system-directive";
import { countTokensExactly } from "./token-count-exact";

export interface SessionChunkLine {
    ordinal: number;
    messageId: string;
    /** Hashes from this raw message only, never from its merged display block. */
    commitHashes?: string[];
}

export interface ChunkBlock {
    role: string;
    startOrdinal: number;
    endOrdinal: number;
    parts: string[];
    partMeta: Array<{ ordinal: number; toolResultBodyTokens: number }>;
    meta: SessionChunkLine[];
    commitHashes: string[];
    /**
     * True when every part in this block came from tool-call summaries only
     * (no textual narrative from the user or assistant). Historian often skips
     * such blocks — that's safe as long as we know the skipped range is
     * tool-only, so we mark the block here and let validation absorb the gap.
     */
    isToolOnly: boolean;
}

const MAX_COMMITS_PER_BLOCK = 5;

export function hasMeaningfulUserText(parts: unknown[]): boolean {
    for (const part of parts) {
        if (part === null || typeof part !== "object") continue;
        const candidate = part as Record<string, unknown>;
        if (candidate.type !== "text" || typeof candidate.text !== "string") continue;
        if (candidate.ignored === true) continue;

        const cleaned = removeSystemReminders(candidate.text)
            .replace(OMO_INTERNAL_INITIATOR_MARKER, "")
            .trim();

        if (!cleaned) continue;
        if (isSystemDirective(cleaned)) continue;
        return true;
    }

    return false;
}

export function extractTexts(parts: unknown[]): string[] {
    const texts: string[] = [];
    for (const part of parts) {
        if (part === null || typeof part !== "object") continue;
        const p = part as Record<string, unknown>;
        if (p.type === "text" && typeof p.text === "string" && p.text.trim().length > 0) {
            texts.push(p.text.trim());
        }
    }
    return texts;
}

/** Count omitted tool-result bodies so pathological splits prefer the largest result boundary. */
export function extractToolResultBodyTokens(parts: unknown[]): number {
    let tokens = 0;
    for (const part of parts) {
        if (part === null || typeof part !== "object") continue;
        const p = part as Record<string, unknown>;
        if (p.type !== "tool") continue;
        const state = p.state as Record<string, unknown> | null;
        if (!state || typeof state !== "object") continue;
        const body = state.output ?? state.error;
        if (body === undefined) continue;
        const text = typeof body === "string" ? body : JSON.stringify(body);
        tokens += Math.ceil(text.length / 4);
    }
    return tokens;
}

/** OpenCode and the Pi dreamer adapter mark a returned, successful result as completed. */
export function hasCompletedToolCall(parts: unknown[]): boolean {
    return parts.some((part) => {
        if (part === null || typeof part !== "object") return false;
        const p = part as Record<string, unknown>;
        if (p.type !== "tool" || typeof p.tool !== "string") return false;
        const state = p.state as Record<string, unknown> | null;
        return !!state && typeof state === "object" && state.status === "completed";
    });
}

/** Extract compact tool-call summaries from message parts.
 *  Returns lines like "TC: Fix lint errors", "TC: read(src/index.ts)" or
 *  "TC: shell(git status --short)". */
export function extractToolCallSummaries(parts: unknown[]): string[] {
    const summaries: string[] = [];
    for (const part of parts) {
        if (part === null || typeof part !== "object") continue;
        const p = part as Record<string, unknown>;
        if (p.type !== "tool" || typeof p.tool !== "string") continue;

        const state = p.state as Record<string, unknown> | null;
        if (!state || typeof state !== "object") continue;
        const input = state.input as Record<string, unknown> | null;
        const metadata = state.metadata as Record<string, unknown> | null;

        // Descriptions can be host-injected and must not hide the call's key
        // argument (e.g. a shell command). A shell call also does not always
        // have one (Pi's bash tool takes none), so extractKeyArg falls back to its command.
        const description =
            (input && typeof input.description === "string" && input.description) ||
            (metadata && typeof metadata.description === "string" && metadata.description);
        const toolName = p.tool as string;
        const keyArg = extractKeyArg(toolName, input);
        if (description) {
            summaries.push(
                keyArg && keyArg !== description
                    ? `TC: ${description} — ${keyArg}`
                    : `TC: ${description}`,
            );
            continue;
        }

        // Fall back to tool_name(key_arg) for common tools
        summaries.push(keyArg ? `TC: ${toolName}(${keyArg})` : `TC: ${toolName}`);
    }
    return summaries;
}

/**
 * Longest command a `TC:` line keeps. Agents usually open a shell command with
 * `cd <absolute path> &&`, which alone can fill the 60 characters other key
 * arguments keep, so a command gets room for what runs after that prefix.
 */
const COMMAND_ARG_MAX_CHARS = 200;

function extractKeyArg(_toolName: string, input: Record<string, unknown> | null): string | null {
    if (!input) return null;
    // File-oriented tools: show the path
    if (typeof input.filePath === "string") return truncateArg(input.filePath);
    if (typeof input.path === "string") return truncateArg(input.path);
    // Search tools: show the pattern/query
    if (typeof input.pattern === "string") return truncateArg(input.pattern);
    if (typeof input.query === "string") return truncateArg(input.query);
    // Symbol tools
    if (typeof input.symbol === "string") return input.symbol;
    // Module tools
    if (typeof input.module === "string") return input.module;
    // Memory/note tools: show the action
    if (typeof input.action === "string") return input.action;
    // Shell tools: show the command on one line. The summarizer never sees tool
    // output, so a shell call without its command tells it nothing about the work.
    if (typeof input.command === "string") {
        return truncateArg(normalizeText(input.command), COMMAND_ARG_MAX_CHARS);
    }
    return null;
}

function truncateArg(value: string, maxLen = 60): string {
    if (value.length <= maxLen) return value;
    return `${value.slice(0, maxLen)}…`;
}

// Keep ai-tokenizer out of the eager module graph. Pi imports this module through
// its system-prompt path during cold start, while token estimates are not needed
// until the first real prompt is processed. Synchronous require preserves the
// estimateTokens API and defers both package loads until that first non-empty call.
type TokenizerLike = {
    encode: (text: string, allowedSpecial: string) => number[];
};
type TokenizerConstructor = new (encoding: unknown) => TokenizerLike;

const TOKENIZER_PACKAGE_DIRS = [
    ["@cortexkit", "opencode-magic-context"],
    ["@cortexkit", "pi-magic-context"],
] as const;
let tokenizer: TokenizerLike | undefined;
let tokenizerLoadAttempted = false;
let tokenizerSyncAttempted = false;
let tokenizerLoadPromise: Promise<boolean> | undefined;
let tokenizerWarningSent = false;
let tokenizerEncodingPath: string | undefined;
let tokenizerImplementationPath: string | undefined;
let tokenizerExactIdentity: string | null | undefined;
let tokenizerSerializedTableBytes: number | null | undefined;

/** Candidate `ai-tokenizer` package directories, in probe order. Exported for
 *  read-session-formatting-tokenizer-roots.test.ts, which pins the compiled-host
 *  case where only the extension's own install tree or the host plugin root can
 *  supply the dependency. */
export function tokenizerPackageRoots(): string[] {
    const cwd = process.cwd();
    const openCodeCache = join(process.env.XDG_CACHE_HOME ?? join(homedir(), ".cache"), "opencode");
    const candidates: string[] = [];
    // Probe a root for both a dependency nested under the plugin package and a
    // copy hoisted directly into the root's own node_modules.
    const probeRoot = (root: string): void => {
        for (const packageDir of TOKENIZER_PACKAGE_DIRS) {
            // Prefer a dependency nested under the plugin over a conflicting
            // version hoisted by the host application.
            candidates.push(
                join(root, "node_modules", ...packageDir, "node_modules", "ai-tokenizer"),
            );
        }
        candidates.push(join(root, "node_modules", "ai-tokenizer"));
    };
    // `findTokenizerImportPaths` binds the first candidate whose package.json
    // resolves, so probe order IS the precedence contract: the launch root and
    // the OpenCode cache are host-specific trees, then the plugin's own install
    // tree (below), and only LAST the host-wide OMP plugin tree.
    for (const root of [cwd, openCodeCache]) {
        probeRoot(root);
    }

    const pushAncestors = (startDir: string): void => {
        let ancestor = startDir;
        while (true) {
            candidates.push(join(ancestor, "node_modules", "ai-tokenizer"));
            const parent = dirname(ancestor);
            if (parent === ancestor) break;
            ancestor = parent;
        }
    };

    pushAncestors(process.argv[1] ? dirname(resolve(process.argv[1])) : cwd);

    // The tree the extension was actually loaded from is the authoritative
    // root: ai-tokenizer is a declared dependency of this package, so its
    // node_modules chain is where a correct install keeps it. The argv walk
    // above cannot reach it under a compiled host binary -- OMP ships as a
    // `bun build --compile` executable whose process.argv[1] is a user CLI
    // argument rather than the module path -- which is exactly when this
    // probe runs, so the run fell back to approximate character counts while
    // ~/.omp/plugins/node_modules/ai-tokenizer sat unused on disk.
    // The host appends a `?mtime=` cache-bust to the loaded module's identity;
    // fileURLToPath drops the query, and dirname is applied to the FILE path so
    // no segment is lost to a trailing slash.
    const ownDir = dirname(fileURLToPath(new URL(import.meta.url)));
    pushAncestors(ownDir);

    // OMP's plugin tree, where a linked install (`omp plugin install <dir>`)
    // leaves the package's hoisted dependencies while the module itself loads
    // from the linked source directory. Same class of host-specific root as the
    // OpenCode cache above, but it MUST stay below the plugin's own install tree:
    // `~/.omp/plugins/node_modules` is a long-lived host-wide tree, so a stale or
    // plugin-unrelated `ai-tokenizer` hoisted there must never outrank the version
    // this package declares in its own tree (probed just above) -- a wrong copy
    // would silently change the vocabulary behind persisted per-message counts and
    // budget/compartment decisions. It is still probed, last, so the linked-source
    // case (where only the host tree carries the dependency) keeps working.
    probeRoot(join(homedir(), ".omp", "plugins"));

    return [...new Set(candidates)];
}

function packageImportTarget(value: unknown): string | undefined {
    if (typeof value === "string") return value;
    if (!value || typeof value !== "object") return undefined;
    const conditions = value as Record<string, unknown>;
    return packageImportTarget(conditions.import) ?? packageImportTarget(conditions.default);
}

function findTokenizerImportPaths(): { tokenizerPath: string; encodingPath: string } | undefined {
    for (const packageRoot of tokenizerPackageRoots()) {
        const packageJsonPath = join(packageRoot, "package.json");
        if (!existsSync(packageJsonPath)) continue;
        try {
            const packageJson = JSON.parse(readFileSync(packageJsonPath, "utf8")) as {
                module?: unknown;
                main?: unknown;
                exports?: Record<string, unknown>;
            };
            const tokenizerTarget =
                packageImportTarget(packageJson.exports?.["."]) ??
                (typeof packageJson.module === "string" ? packageJson.module : undefined) ??
                (typeof packageJson.main === "string" ? packageJson.main : undefined);
            const encodingTarget = packageImportTarget(packageJson.exports?.["./encoding/claude"]);
            if (!tokenizerTarget || !encodingTarget) continue;
            return {
                tokenizerPath: realpathSync(join(packageRoot, tokenizerTarget)),
                encodingPath: realpathSync(join(packageRoot, encodingTarget)),
            };
        } catch {
            // Try the next npm layout; the caller warns if none is usable.
        }
    }
    return undefined;
}

function constructTokenizer(tokenizerModule: unknown, claudeEncoding: unknown): TokenizerLike {
    const typedModule = tokenizerModule as {
        default?: TokenizerConstructor;
        Tokenizer?: TokenizerConstructor;
    };
    const Tokenizer = typedModule.default ?? typedModule.Tokenizer;
    if (!Tokenizer) {
        throw new Error("ai-tokenizer does not expose a Tokenizer constructor");
    }
    return new Tokenizer(claudeEncoding);
}

function loadTokenizer(): TokenizerLike {
    // Non-literal specifiers keep Bun's bundler static analysis from folding the
    // Claude vocabulary into the eager chunk.
    const requireFromThisModule = createRequire(import.meta.url);
    const encodingSpecifier = "ai-tokenizer/encoding/" + "claude";
    tokenizerEncodingPath = requireFromThisModule.resolve(encodingSpecifier);
    tokenizerExactIdentity = undefined;
    tokenizerSerializedTableBytes = undefined;
    const active = constructTokenizer(
        requireFromThisModule("ai-" + "tokenizer"),
        requireFromThisModule(encodingSpecifier),
    );
    try {
        tokenizerImplementationPath = requireFromThisModule.resolve("ai-" + "tokenizer");
    } catch {
        // A runtime can load the package without providing a hashable entry path.
        tokenizerImplementationPath = undefined;
    }
    return active;
}

async function loadTokenizerFromInstalledPackage(): Promise<TokenizerLike> {
    const installedPaths = findTokenizerImportPaths();
    if (!installedPaths) {
        throw new Error(
            "ai-tokenizer was not found under the project, runtime, or OpenCode cache node_modules roots",
        );
    }
    const [tokenizerModule, claudeEncoding] = await Promise.all([
        import(pathToFileURL(installedPaths.tokenizerPath).href),
        import(pathToFileURL(installedPaths.encodingPath).href),
    ]);
    tokenizerEncodingPath = installedPaths.encodingPath;
    tokenizerImplementationPath = installedPaths.tokenizerPath;
    tokenizerExactIdentity = undefined;
    tokenizerSerializedTableBytes = undefined;
    return constructTokenizer(tokenizerModule, claudeEncoding);
}

export interface TokenizerNativeMemoryStats {
    loaded: boolean;
    loadAttempted: boolean;
    tableBytes: number | null;
    tablePath: string | null;
}

function serializedTokenizerTableBytes(entryPath: string): number | null {
    const root = dirname(entryPath);
    const pending = [entryPath];
    const visited = new Set<string>();
    let total = 0;
    try {
        while (pending.length > 0) {
            const nextPath = pending.pop();
            if (!nextPath) break;
            const path = realpathSync(nextPath);
            if (visited.has(path)) continue;
            visited.add(path);
            total += statSync(path).size;
            const source = readFileSync(path, "utf8");
            const localImports = source.matchAll(
                /(?:require\(|\bfrom\s+|\bimport\()\s*["'](\.\.?\/[^"']+)["']/g,
            );
            for (const match of localImports) {
                const specifier = match[1];
                if (!specifier) continue;
                const dependency = resolve(dirname(path), specifier);
                if (dependency.startsWith(root)) pending.push(dependency);
            }
        }
        return total;
    } catch {
        return null;
    }
}

/** Serialized vocabulary bytes are the only tokenizer size exposed by ai-tokenizer. */
export function getTokenizerNativeMemoryStats(): TokenizerNativeMemoryStats {
    if (tokenizerSerializedTableBytes === undefined) {
        tokenizerSerializedTableBytes = tokenizerEncodingPath
            ? serializedTokenizerTableBytes(tokenizerEncodingPath)
            : null;
    }
    return {
        loaded: tokenizer !== undefined,
        loadAttempted:
            tokenizerLoadAttempted || tokenizerSyncAttempted || tokenizerLoadPromise !== undefined,
        tableBytes: tokenizerSerializedTableBytes,
        tablePath: tokenizerEncodingPath ?? null,
    };
}

function warnTokenizerFallback(error: unknown): void {
    if (tokenizerWarningSent) return;
    tokenizerWarningSent = true;
    const reason = error instanceof Error ? error.message : String(error);
    log(
        "[magic-context] ai-tokenizer is unavailable; using approximate character-based token counts for this process. Token budgets, persisted per-message counts, and protected-tail/compartment boundaries may be less accurate until restart:",
        reason,
    );
}

export async function preloadTokenizer(): Promise<boolean> {
    if (tokenizer) return true;
    if (tokenizerLoadAttempted) return false;
    if (tokenizerLoadPromise) return tokenizerLoadPromise;

    tokenizerLoadPromise = (async () => {
        try {
            if (tokenizerSyncAttempted) {
                // The bare specifier already failed synchronously; retrying it
                // would only repeat that failure.
                tokenizer = await loadTokenizerFromInstalledPackage();
            } else {
                try {
                    tokenizer = loadTokenizer();
                } catch {
                    tokenizer = await loadTokenizerFromInstalledPackage();
                }
            }
            tokenizerLoadAttempted = true;
            return true;
        } catch (error) {
            tokenizerLoadAttempted = true;
            warnTokenizerFallback(error);
            return false;
        } finally {
            tokenizerLoadPromise = undefined;
        }
    })();
    return tokenizerLoadPromise;
}

function getTokenizer(): TokenizerLike | undefined {
    if (tokenizer || tokenizerLoadAttempted) return tokenizer;
    // A failed synchronous load must not latch the process onto the heuristic:
    // preloadTokenizer() can still import the installed package asynchronously.
    if (tokenizerSyncAttempted) return undefined;
    tokenizerSyncAttempted = true;
    try {
        tokenizer = loadTokenizer();
    } catch {
        // Nothing is logged here: every host preloads the tokenizer at start,
        // the preload can still import the installed package, and a preload
        // that gives up logs the fallback warning itself.
    }
    return tokenizer;
}

function estimateTokensHeuristically(text: string): number {
    return Math.ceil(text.length / 3.5);
}

// Mixed prose, code, numbers, non-ASCII text and a special-token literal, so a
// tokenizer whose vocabulary counts differently is likely to give another count.
const TOKEN_ESTIMATOR_SAMPLE =
    'Coverage check: const windows = chunk(text, 0x1f, 512); // ok? "naïve" café 日本語 <EOT> 3.14159 ->  done.';
let estimatorFingerprintTokenizer: TokenizerLike | undefined;
let estimatorFingerprint = "";

/**
 * Short identity of the estimator `estimateTokens` currently uses. Results that
 * depend on token counts and outlive the process (such as where embedding
 * windows were split) record it, so a process running a different estimator
 * (the character heuristic after a failed tokenizer load, or a tokenizer that
 * counts differently) recomputes them instead of trusting them. Reads the
 * tokenizer directly so callers counting `estimateTokens` calls are unaffected.
 */
export function getTokenEstimatorFingerprint(): string {
    const activeTokenizer = getTokenizer();
    if (!activeTokenizer) {
        return `heuristic:${estimateTokensHeuristically(TOKEN_ESTIMATOR_SAMPLE)}`;
    }
    if (estimatorFingerprintTokenizer === activeTokenizer) return estimatorFingerprint;
    let fingerprint: string;
    try {
        fingerprint = `tokenizer:${activeTokenizer.encode(TOKEN_ESTIMATOR_SAMPLE, "all").length}`;
    } catch {
        // Still an exact identity: the same tokenizer fails on the sample the same way.
        fingerprint = "tokenizer:sample-unencodable";
    }
    estimatorFingerprintTokenizer = activeTokenizer;
    estimatorFingerprint = fingerprint;
    return fingerprint;
}

/** Admission must refuse rather than treating a heuristic fallback as an exact count. */
export function hasTokenizerForFit(): boolean {
    return getTokenizer() !== undefined;
}

/** Size check that keeps refusal-only estimates from expensive tokenization;
 * shared estimates still tokenize whole texts. */
export function tokenCountUsesByteBound(text: string): boolean {
    return text.length > 1024 * 1024 || /[\p{L}\p{N}]{16385}/u.test(text);
}

/** Hash the installed implementation and vocabulary, not their installation paths. */
function exactTokenizerIdentity(): string | undefined {
    if (tokenizerExactIdentity !== undefined) return tokenizerExactIdentity ?? undefined;
    tokenizerExactIdentity = null;
    if (!tokenizerImplementationPath || !tokenizerEncodingPath) return;
    try {
        // Change the epoch if the local encoder's token semantics ever change.
        const digest = nodeCrypto.createHash("sha256").update("magic-context-exact-claude-v1\0");
        const pending = [tokenizerImplementationPath, tokenizerEncodingPath];
        const root = `${dirname(realpathSync(tokenizerImplementationPath))}${sep}`;
        const visited = new Set<string>();
        let bytes = 0;
        while (pending.length) {
            const entry = pending.pop();
            if (!entry) continue;
            const path = realpathSync(entry);
            if (visited.has(path)) continue;
            if (!path.startsWith(root) || visited.size >= 32) return;
            visited.add(path);
            bytes += statSync(path).size;
            if (bytes > 16 * 1024 * 1024) return;
            const source = readFileSync(path, "utf8");
            digest.update(`${source.length}:`).update(source);
            for (const match of source.matchAll(
                /(?:require\(|\bfrom\s+|\bimport\()\s*["'](\.\.?\/[^"']+)["']/g,
            )) {
                if (match[1]) pending.push(resolve(dirname(path), match[1]));
            }
        }
        tokenizerExactIdentity = digest.digest("hex");
        return tokenizerExactIdentity;
    } catch {
        // Unknown package layouts cannot provide a reusable identity.
        return undefined;
    }
}

export function estimateTokens(text: string, scope?: "session"): number {
    if (!text) return 0;
    const activeTokenizer = getTokenizer();
    if (!activeTokenizer) return estimateTokensHeuristically(text);
    try {
        // Encode with allowedSpecial="all" so literal special-token strings (e.g.
        // `<EOT>` in tool output) are counted as text instead of throwing. The
        // count is the library's, but long unbroken runs are merged without its
        // quadratic loop (see token-count-exact.ts).
        return scope === "session"
            ? countWithTokenSidecar(text, exactTokenizerIdentity, () =>
                  countTokensExactly(activeTokenizer, text),
              )
            : countTokensExactly(activeTokenizer, text);
    } catch (error) {
        // Estimation must not fail a prompt. Latch the deterministic fallback for
        // the rest of this process so identical text does not alternate between
        // exact and approximate counts as cache/budget decisions are made.
        tokenizer = undefined;
        tokenizerLoadAttempted = true;
        warnTokenizerFallback(error);
        return estimateTokensHeuristically(text);
    }
}

const LITERAL_MEMO_KEY_UNITS = 64;
const isWellFormed = (String.prototype as { isWellFormed?: () => boolean }).isWellFormed;

/** The ways to hash that this runtime has, the quickest first. */
const memoKeyHashers = {
    bun: typeof Bun === "undefined" ? undefined : Bun.hash,
    // One call costs Node about a third of creating a Hash object per text.
    once: (
        nodeCrypto as {
            hash?: (algorithm: string, text: string, encoding: "base64url") => string;
        }
    ).hash,
};

/**
 * A short key for `text`, so that the shared memo's size doesn't depend on how
 * long the texts are. Two texts with one key would share a count; with 128 bits
 * or more that doesn't happen by accident.
 */
export function compactTokenCountKey(text: string, hashers = memoKeyHashers): string {
    // Reserve one NUL for hash keys and two for escaped literal keys.
    if (text.length <= LITERAL_MEMO_KEY_UNITS) return text.startsWith("\0") ? `\0${text}` : text;
    const prefix = `\0${text.length}:`;
    if (isWellFormed?.call(text)) {
        const { bun, once } = hashers;
        if (bun) {
            return `${prefix}${bun.xxHash3(text).toString(36)}:${bun.wyhash(text).toString(36)}`;
        }
        if (once) return `${prefix}${once("sha256", text, "base64url")}`;
    }
    // Hashing as UTF-8 would turn different lone surrogates into the same
    // character, and with them the keys of different texts.
    return `${prefix}${nodeCrypto.createHash("sha256").update(text, "utf16le").digest("base64url")}`;
}

/** Bounded counts by content; fallback invalidates counts from the previous tokenizer. */
export function createTokenCountMemo(
    maxEntries: number,
    maxBytes: number,
    scope?: "session",
    compactKeys = false,
    currentTokenizer: () => unknown = getTokenizer,
): (text: string) => number {
    const counts = new Map<string, { tokenizer: unknown; tokens: number }>();
    let bytes = 0;
    const entryBytes = (key: string) => (compactKeys ? 96 : 0) + key.length * 2;
    return (text) => {
        const key = compactKeys ? compactTokenCountKey(text) : text;
        const cached = counts.get(key);
        if (cached && cached.tokenizer === currentTokenizer()) return cached.tokens;
        const tokens = estimateTokens(text, scope);
        const cost = entryBytes(key);
        if (cached) {
            bytes -= cost;
            counts.delete(key);
        }
        if (cost <= maxBytes) {
            while (counts.size >= maxEntries || bytes + cost > maxBytes) {
                const oldest = counts.keys().next().value;
                if (oldest === undefined) break;
                bytes -= entryBytes(oldest);
                counts.delete(oldest);
            }
            counts.set(key, { tokenizer: currentTokenizer(), tokens });
            bytes += cost;
        }
        return tokens;
    };
}

/** The wire and reclaim walkers share this memo across all sessions. */
export const estimateMemoizedSessionTokens = createTokenCountMemo(
    500_000,
    128 * 1024 * 1024,
    "session",
    true,
);

const promptTokenCounts = new Map<
    string,
    { tokenizer: ReturnType<typeof getTokenizer>; tokens: number }
>();
let promptTokenCountBytes = 0;
const PROMPT_TOKEN_COUNT_BYTES = 8 * 1024 * 1024;

/** Count identical fixed historian prompts once, without borrowing counts after tokenizer fallback. */
export function estimateFixedPromptTokens(text: string): number {
    const activeTokenizer = getTokenizer();
    const cached = promptTokenCounts.get(text);
    if (cached && cached.tokenizer === activeTokenizer) {
        promptTokenCounts.delete(text);
        promptTokenCounts.set(text, cached);
        return cached.tokens;
    }
    const tokens = estimateTokens(text);
    if (cached) {
        promptTokenCountBytes -= text.length * 2;
        promptTokenCounts.delete(text);
    }
    if (text.length * 2 <= PROMPT_TOKEN_COUNT_BYTES) {
        while (
            promptTokenCounts.size >= 64 ||
            promptTokenCountBytes + text.length * 2 > PROMPT_TOKEN_COUNT_BYTES
        ) {
            const oldest = promptTokenCounts.keys().next().value;
            if (oldest === undefined) break;
            promptTokenCountBytes -= oldest.length * 2;
            promptTokenCounts.delete(oldest);
        }
        promptTokenCounts.set(text, { tokenizer: getTokenizer(), tokens });
        promptTokenCountBytes += text.length * 2;
    }
    return tokens;
}

export function normalizeText(text: string): string {
    return text.replace(/\s+/g, " ").trim();
}

export function compactRole(role: string): string {
    if (role === "assistant") return "A";
    if (role === "user") return "U";
    return role.slice(0, 1).toUpperCase() || "M";
}

export function formatBlock(block: ChunkBlock): string {
    const range =
        block.startOrdinal === block.endOrdinal
            ? `[${block.startOrdinal}]`
            : `[${block.startOrdinal}-${block.endOrdinal}]`;
    const commitSuffix =
        block.commitHashes.length > 0 ? ` commits: ${block.commitHashes.join(", ")}` : "";
    return `${range} ${block.role}:${commitSuffix} ${block.parts.join(" / ")}`;
}

export function extractCommitHashes(text: string): string[] {
    const hashes: string[] = [];
    const seen = new Set<string>();
    for (const match of text.matchAll(createCommitHashExtractPattern())) {
        const hash = match[1]?.toLowerCase();
        if (!hash || seen.has(hash)) continue;
        seen.add(hash);
        hashes.push(hash);
        if (hashes.length >= MAX_COMMITS_PER_BLOCK) break;
    }
    return hashes;
}

export function compactTextForSummary(
    text: string,
    role: string,
): { text: string; commitHashes: string[] } {
    const commitHashes = role === "assistant" ? extractCommitHashes(text) : [];
    if (commitHashes.length === 0 || !COMMIT_VERB_PATTERN.test(text)) {
        return { text, commitHashes };
    }

    const withoutHashes = text
        .replace(createCommitHashExtractPattern(), "")
        .replace(/\(\s*\)/g, "")
        .replace(/\s+,/g, ",")
        .replace(/,\s*,+/g, ", ")
        .replace(/\s{2,}/g, " ")
        .replace(/\s+([,.;:])/g, "$1")
        .trim();

    return {
        text: withoutHashes.length > 0 ? withoutHashes : text,
        commitHashes,
    };
}

export function mergeCommitHashes(existing: string[], next: string[]): string[] {
    if (next.length === 0) return existing;
    const merged = [...existing];
    for (const hash of next) {
        if (merged.includes(hash)) continue;
        merged.push(hash);
        if (merged.length >= MAX_COMMITS_PER_BLOCK) break;
    }
    return merged;
}
