import { pruneNestedConfigLeaf } from "./prune-config-leaf";
import { MagicContextConfigSchema, PROTECTED_TOKENS_MIN } from "./schema/magic-context";

const MAX_RECOVERY_ROUNDS = 16;
const GENERIC_ZOD_PREFIXES = ["Too big", "Too small", "Invalid input", "Invalid", "Expected"];

function appendUnique(list: string[], ...values: string[]): void {
    for (const value of values) {
        if (!list.includes(value)) list.push(value);
    }
}

// Resolved strings can contain secrets. Report their length, not their value.
function redactConfigValue(value: unknown): string {
    if (value === undefined) return "<missing>";
    if (value === null) return "null";
    if (typeof value === "string")
        return `string, ${value.length} char${value.length === 1 ? "" : "s"}`;
    if (typeof value === "number") return `number ${value}`;
    if (typeof value === "boolean") return `boolean ${value}`;
    if (Array.isArray(value)) return `array, ${value.length} item${value.length === 1 ? "" : "s"}`;
    if (typeof value === "object") return `object with keys [${Object.keys(value).join(", ")}]`;
    return typeof value;
}

export function formatProtectedTokensBelowMinWarning(value: number): string {
    return `protected_tokens is a token floor (minimum ${PROTECTED_TOKENS_MIN}, default derived from the context window); ${value} looks like the old protected_tags count. Remove the key to use the default, or set a token count such as 16000.`;
}

function pruneBlock(value: unknown, paths: PropertyKey[][]) {
    if (
        paths.some((path) => path.length < 2) ||
        typeof value !== "object" ||
        value === null ||
        Array.isArray(value)
    ) {
        return null;
    }
    let block = { ...(value as Record<string, unknown>) };
    const leaves: string[] = [];
    for (const path of paths) {
        const result = pruneNestedConfigLeaf(block, path.slice(1));
        if (!result) return null;
        block = result.block;
        leaves.push(result.removed);
    }
    return { block, leaves };
}

export function recoverSchemaConfig(
    migrated: Record<string, unknown>,
    parsed: ReturnType<typeof MagicContextConfigSchema.safeParse>,
    recoveredTopLevelKeys: string[],
    recoveredFieldPaths: string[],
    includeIssueReasons = false,
) {
    const warnings: string[] = [];
    if (parsed.success) return { config: parsed.data, warnings };

    const defaults = MagicContextConfigSchema.parse({});
    // A retry can expose a refinement that did not run with invalid fields.
    // Keep the migrated input so a legacy alias cannot bring back a removed field.
    const patched = { ...migrated };
    for (let round = 0; round < MAX_RECOVERY_ROUNDS && !parsed.success; round++) {
        const issues = new Map<string, { paths: PropertyKey[][]; reason?: string }>();
        for (const issue of parsed.error.issues) {
            const topKey = issue.path[0];
            if (topKey === undefined) continue;
            const key = String(topKey);
            const entry = issues.get(key) ?? { paths: [] };
            if (issue.code === "unrecognized_keys") {
                for (const leaf of issue.keys) entry.paths.push([...issue.path, leaf]);
            } else {
                entry.paths.push(issue.path);
            }
            if (
                includeIssueReasons &&
                !entry.reason &&
                issue.message &&
                !GENERIC_ZOD_PREFIXES.some((prefix) => issue.message.startsWith(prefix))
            ) {
                entry.reason = issue.message;
            }
            issues.set(key, entry);
        }

        let changed = false;
        for (const [key, { paths, reason }] of issues) {
            if (!Object.hasOwn(patched, key)) continue;
            changed = true;
            appendUnique(recoveredTopLevelKeys, key);
            const value = patched[key];
            const suffix = reason ? ` ${reason}` : "";
            // In the last round, try block defaults before discarding unrelated settings.
            const pruned = round + 1 < MAX_RECOVERY_ROUNDS ? pruneBlock(value, paths) : null;
            if (pruned) {
                patched[key] = pruned.block;
                const removed = pruned.leaves.map((leaf) => `${key}.${leaf}`);
                appendUnique(recoveredFieldPaths, ...removed);
                warnings.push(
                    `"${key}": invalid nested field(s) ${removed.map((leaf) => `"${leaf}"`).join(", ")}, using defaults for those.${suffix}`,
                );
                continue;
            }

            appendUnique(recoveredFieldPaths, key);
            delete patched[key];
            if (key === "historian" || key === "dreamer") {
                warnings.push(
                    `"${key}": invalid agent configuration, ignoring. Check your magic-context.jsonc.`,
                );
            } else if (
                key === "protected_tokens" &&
                typeof value === "number" &&
                value < PROTECTED_TOKENS_MIN
            ) {
                warnings.push(formatProtectedTokensBelowMinWarning(value));
            } else {
                const defaultValue = (defaults as unknown as Record<string, unknown>)[key];
                warnings.push(
                    `"${key}": invalid value (${redactConfigValue(value)}), using default ${JSON.stringify(defaultValue)}.${suffix}`,
                );
            }
        }
        if (!changed) break;
        parsed = MagicContextConfigSchema.safeParse(patched);
    }
    if (parsed.success) return { config: parsed.data, warnings };

    warnings.push("Config recovery failed, using all defaults.");
    appendUnique(
        recoveredFieldPaths,
        "embedding",
        "memory",
        "subc",
        "shadow_embedding",
        "allow_home_project",
    );
    return { config: defaults, warnings };
}
