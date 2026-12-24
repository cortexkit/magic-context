#!/usr/bin/env bun
/**
 * Lists every path the plugin accepts in a project's `.cortexkit/magic-context.jsonc`,
 * with the shapes its value may have, and writes project files that use them all.
 *
 * The CortexKit module (`crates/mc-module`) reads the same file under its own
 * schema, so its tests compare this list with that schema.
 *
 * Settings the plugin strips or ignores in a project file are listed too: a
 * file that holds them still loads.
 *
 * Run: bun packages/plugin/scripts/project-settings-paths.ts
 * Output: crates/mc-module/testdata/plugin-project-settings/
 */

import * as path from "node:path";
import { stripUnsafeProjectConfigFields } from "../src/config/project-security";
import { PiThinkingLevelSchema } from "../src/config/schema/magic-context";
import { CANONICAL_DREAM_TASKS } from "../src/features/magic-context/dreamer/task-registry";
import { buildSchema } from "./build-schema";
import { writeIfChanged } from "./write-if-changed";

type JsonSchema = Record<string, unknown>;
type Document = Record<string, unknown>;

export const OUTPUT_DIR = path.resolve(
    import.meta.dir,
    "../../../crates/mc-module/testdata/plugin-project-settings",
);

/** One kind of value a path takes. `any` is a value the plugin doesn't check. */
export interface Shape {
    type: "any" | "array" | "boolean" | "integer" | "number" | "object" | "string";
    const?: unknown;
    enum?: unknown[];
    minimum?: number;
    maximum?: number;
    exclusiveMinimum?: number;
    minLength?: number;
    pattern?: string;
}

export interface AcceptedPath {
    /** A JSON pointer, with `*` for any key of a map and `[]` for an array's items. */
    path: string;
    shapes: Shape[];
    /** The Zod schema doesn't name it: the loader reads, migrates or strips it first. */
    outside_schema?: true;
    /** The plugin strips it from project files unread, so a value of any shape loads. */
    stripped?: true;
    /** Project files that hold this path and little else, for each shape and its limits. */
    examples: Document[];
}

const CONSTRAINTS = [
    "const",
    "enum",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "minLength",
    "pattern",
] as const;

const object = (properties: JsonSchema): JsonSchema => ({ type: "object", properties });
const either = (...anyOf: JsonSchema[]): JsonSchema => ({ anyOf });
const text = { type: "string" };
const flag = { type: "boolean" };
const number = { type: "number" };
const switchable = either(flag, object({ enabled: flag }));

/** Keys the loader reads from the file itself; the Zod schema doesn't name them. */
const BESIDE_THE_SCHEMA = object({
    disabled_hooks: { type: "array", items: text },
    command: {
        type: "object",
        additionalProperties: {
            ...object({
                template: text,
                description: text,
                agent: text,
                model: text,
                subtask: flag,
            }),
            required: ["template"],
        },
    },
});

const thinkingLevel = { type: "string", enum: PiThinkingLevelSchema.unwrap().options };
const flatEntry = either(text, {
    ...object({ model: text, variant: text, thinking_level: thinkingLevel }),
    required: ["model"],
});
const FLAT_MODEL = {
    model: flatEntry,
    fallback_models: either(text, { type: "array", items: flatEntry }),
    variant: text,
    thinking_level: thinkingLevel,
};
const perTask = (task: JsonSchema): JsonSchema =>
    object(Object.fromEntries(CANONICAL_DREAM_TASKS.map((name) => [name, task])));
const RETIRED_TASK = object({ schedule: text, broad_interval_days: number });

/**
 * Older spellings the loader still migrates or removes before the Zod schema
 * sees the file. Each entry is one generation of files, because the
 * migrations don't expect the spellings of two generations in one file.
 * Written by hand; the test checks that the loader reacts to each.
 *
 * `dreamer.task_timeout_minutes` is not here: its migration writes a value the
 * schema refuses, so the loader reports an invalid setting.
 */
const OLDER_SPELLINGS: JsonSchema[] = [
    // removed-agent-config.ts, migrate-experimental.ts, agent-disable.ts
    object({
        sidekick: {},
        experimental: object({
            temporal_awareness: flag,
            caveman_text_compression: object({ enabled: flag }),
            auto_search: object({ enabled: flag }),
            git_commit_indexing: object({ enabled: flag }),
            mural: switchable,
            user_memories: switchable,
            pin_key_files: switchable,
        }),
        historian: object({ enabled: flag }),
        dreamer: object({ enabled: flag, prompt: {}, tools: {}, permission: {} }),
    }),
    // raw-loader.ts: model settings from before each harness had its own block
    object({
        historian: object(FLAT_MODEL),
        dreamer: object({
            ...FLAT_MODEL,
            tasks: perTask(
                object({ ...FLAT_MODEL, timeout_minutes: { type: "number", minimum: 5 } }),
            ),
        }),
    }),
    // migrate-dreamer-v2.ts: one schedule for a list of tasks
    object({
        dreamer: object({
            schedule: text,
            tasks: { type: "array", items: text },
            max_runtime_minutes: number,
            user_memories: object({
                enabled: flag,
                promotion_threshold: { type: "number", minimum: 2, maximum: 20 },
            }),
            pin_key_files: object({ enabled: flag, token_budget: number, min_reads: number }),
        }),
    }),
    // migrate-dreamer-v2.ts: tasks that were folded into others, and their old cadence
    object({
        dreamer: object({
            tasks: object({
                "maintain-memory": RETIRED_TASK,
                consolidate: RETIRED_TASK,
                "archive-stale": RETIRED_TASK,
                improve: RETIRED_TASK,
            }),
        }),
    }),
    object({
        dreamer: object({
            tasks: merge(
                perTask(object({ broad_interval_days: number })),
                object({ "key-files": RETIRED_TASK }),
            ),
        }),
    }),
];

/** Values for settings whose text has a form the JSON Schema doesn't state. */
const EXAMPLES: [RegExp, unknown[]][] = [
    [/^\/language$/, ["de"]],
    [/^\/dreamer\/schedule$/, ["02:00-06:00"]],
    [/^\/dreamer\/tasks\/[^/]+\/schedule$/, ["0 3 * * *", ""]],
    [/^\/dreamer\/tasks\/\[\]$/, ["verify"]],
    [/^\/cache_ttl(\/|$)/, ["1h"]],
    [/\/color$/, ["#a1b2c3"]],
    [/^\/dashboard\/opencode_db_paths\/\[\]$/, ["/srv/opencode.db"]],
    [/^\/historian\/expand_tools\/\*$/, ["${input.path}"]],
];

/** An example key for each kind of map. */
const MAP_KEYS: [RegExp, string][] = [
    [/\/tasks$/, "curate"],
    [/^\/command$/, "check"],
    [/^\/profiles$/, "work"],
    [/\/tool_descriptions$/, "ctx_search"],
    [/\/(tools|expand_tools|protected_tools|bash)$/, "read"],
    [/./, "openai/gpt-5"],
];

const mapKey = (at: string): string => MAP_KEYS.find(([pattern]) => pattern.test(at))?.[1] ?? "key";
const escapeKey = (key: string): string => key.replaceAll("~", "~0").replaceAll("/", "~1");
const unescapeKey = (part: string): string => part.replaceAll("~1", "/").replaceAll("~0", "~");
const isObject = (value: unknown): value is Document =>
    typeof value === "object" && value !== null && !Array.isArray(value);

function distinct<T>(items: T[]): T[] {
    return items.filter(
        (item, index) => items.findIndex((other) => Bun.deepEquals(other, item)) === index,
    );
}

/** The schemas a value may follow; one when there is no choice. */
function alternatives(node: JsonSchema): JsonSchema[] {
    const choices = (node.anyOf ?? node.oneOf) as JsonSchema[] | undefined;
    return choices ? choices.flatMap(alternatives) : [node];
}

/** Both schemas in one: objects by member, anything else as a choice. */
function merge(left: JsonSchema | undefined, right: JsonSchema): JsonSchema {
    if (!left) return right;
    const choices = [...alternatives(left)];
    for (const added of alternatives(right)) {
        const at = choices.findIndex((known) => known.properties && added.properties);
        const known = choices[at];
        if (!known) {
            choices.push(added);
            continue;
        }
        const properties = { ...(known.properties as JsonSchema) };
        for (const [key, value] of Object.entries(added.properties as JsonSchema)) {
            properties[key] = merge(properties[key] as JsonSchema | undefined, value as JsonSchema);
        }
        choices[at] = { ...known, properties };
    }
    return choices.length === 1 ? (choices[0] as JsonSchema) : { anyOf: choices };
}

function shapeOf(node: JsonSchema): Shape {
    const shape: Record<string, unknown> = { type: node.type ?? "any" };
    for (const key of CONSTRAINTS) {
        const value = node[key];
        // Zod states the range of safe integers on every whole number.
        if (value === undefined || Math.abs(value as number) === Number.MAX_SAFE_INTEGER) continue;
        shape[key] = value;
    }
    return shape as unknown as Shape;
}

/** Every path under `node`, with the schemas its value may follow. */
function collect(node: JsonSchema, at = "", nodes = new Map<string, JsonSchema[]>()) {
    for (const choice of alternatives(node)) {
        const known = nodes.get(at) ?? [];
        nodes.set(at, [...known, choice]);
        for (const [key, value] of Object.entries((choice.properties ?? {}) as JsonSchema)) {
            collect(value as JsonSchema, `${at}/${escapeKey(key)}`, nodes);
        }
        if (isObject(choice.additionalProperties)) {
            collect(choice.additionalProperties, `${at}/*`, nodes);
        }
        if (choice.items) collect(choice.items as JsonSchema, `${at}/[]`, nodes);
    }
    return nodes;
}

/** Values `node` takes: each choice, both ends of a range, and a fraction where one is allowed. */
function values(node: JsonSchema, at: string): unknown[] {
    const chosen = EXAMPLES.find(([pattern]) => pattern.test(at))?.[1];
    if (chosen && node.type === "string") return chosen;
    if (node.const !== undefined) return [node.const];
    if (node.enum) return node.enum as unknown[];
    const shape = shapeOf(node);
    switch (shape.type) {
        case "any":
            return ["text", 20, { enabled: true }];
        case "string":
            return ["text"];
        case "boolean":
            return [true, false];
        case "array":
            return [[]];
        case "object": {
            const properties = (node.properties ?? {}) as Record<string, JsonSchema>;
            const required = (node.required ?? []) as string[];
            return [
                Object.fromEntries(
                    required.map((key) => [
                        key,
                        values(alternatives(properties[key] ?? {})[0] ?? {}, `${at}/${key}`)[0],
                    ]),
                ),
            ];
        }
    }
    const low = shape.minimum ?? (shape.exclusiveMinimum ?? 0) + 1;
    const high = shape.maximum;
    const range = high === undefined ? [low] : [low, high];
    if (shape.type === "integer") return range;
    return [...range, high !== undefined && low + 0.5 > high ? (low + high) / 2 : low + 0.5];
}

/** A project file that holds `value` at `at`. */
function documentWith(at: string, value: unknown): Document {
    const parts = at.split("/").slice(1);
    let inner = value;
    for (let index = parts.length - 1; index >= 0; index--) {
        const part = parts[index] as string;
        if (part === "[]") inner = [inner];
        else {
            const key =
                part === "*" ? mapKey(`/${parts.slice(0, index).join("/")}`) : unescapeKey(part);
            inner = { [key]: inner };
        }
    }
    return inner as Document;
}

function holds(document: Document, at: string): boolean {
    let value: unknown = document;
    const parts = at.split("/").slice(1);
    for (const [index, part] of parts.entries()) {
        if (part === "[]") {
            if (!Array.isArray(value) || value.length === 0) return false;
            value = value[0];
            continue;
        }
        const key =
            part === "*" ? mapKey(`/${parts.slice(0, index).join("/")}`) : unescapeKey(part);
        if (!isObject(value) || !Object.hasOwn(value, key)) return false;
        value = value[key];
    }
    return true;
}

/** Whether the plugin removes `value` at `at` from a project file unread. */
function strips(at: string, value: unknown): boolean {
    const document = structuredClone(documentWith(at, value));
    stripUnsafeProjectConfigFields(document);
    return !holds(document, at);
}

const lastPart = (at: string): string => at.slice(at.lastIndexOf("/") + 1);

/**
 * Add the settings that only the plugin's project filter names, such as a
 * `prompt` in a task's block: the schema would refuse them, but they are
 * removed before it sees the file. Found by offering every name in `known` to
 * every group that `known` doesn't already have it in.
 */
function addStrippedOnly(root: JsonSchema, known: Set<string>, names: string[]): void {
    for (const [at, choices] of collect(root)) {
        const groups = choices.filter((node) => node.properties);
        // Where a made-up name goes too, the filter removes the whole group.
        if (groups.length === 0 || strips(`${at}/no-such-setting`, "text")) continue;
        for (const name of names) {
            if (known.has(`${at}/${name}`) || !strips(`${at}/${name}`, "text")) continue;
            for (const group of groups) (group.properties as JsonSchema)[name] = {};
        }
    }
}

/** What each kind of project file may hold: today's settings, then each older generation. */
function generations(): JsonSchema[] {
    const all = [merge(buildSchema(), BESIDE_THE_SCHEMA), ...OLDER_SPELLINGS];
    const known = new Set(collect(all.reduce(merge)).keys());
    const names = distinct([...known].map(lastPart)).filter(
        (name) => !["", "*", "[]"].includes(name),
    );
    return all.map((shared) => {
        // A plain copy: a block used twice is one object, and each place gets its own additions.
        const root = JSON.parse(JSON.stringify(shared)) as JsonSchema;
        addStrippedOnly(root, known, names);
        return root;
    });
}

/** Every accepted path, sorted. */
export function acceptedPaths(): AcceptedPath[] {
    const schema = collect(buildSchema());
    const all = collect(generations().reduce(merge));
    all.delete("");
    const offered = new Map(
        [...all].map(([at, nodes]) => [at, distinct(nodes.flatMap((node) => values(node, at)))]),
    );
    const readSomewhere = [...offered]
        .filter(([at, choices]) => !choices.every((value) => strips(at, value)))
        .map(([at]) => at);
    return [...all]
        .sort(([a], [b]) => (a < b ? -1 : 1))
        .map(([at, nodes]) => {
            // A group counts as stripped only when nothing in it is read.
            const stripped = !readSomewhere.some(
                (read) => read === at || read.startsWith(`${at}/`),
            );
            return {
                path: at,
                shapes: distinct(nodes.map(shapeOf)),
                ...(schema.has(at) ? {} : { outside_schema: true as const }),
                ...(stripped ? { stripped: true as const } : {}),
                examples: (offered.get(at) ?? []).map((value) => documentWith(at, value)),
            };
        });
}

/** The value of `node` with everything it can hold, taking choice `round` of each. */
function full(node: JsonSchema, at: string, round: number): unknown {
    const choices = alternatives(node);
    const choice = choices[round % choices.length] as JsonSchema;
    if (choice.type === "array") {
        return alternatives((choice.items ?? {}) as JsonSchema).map((item) =>
            full(item, `${at}/[]`, round),
        );
    }
    if (choice.type === "object") {
        const members: Document = {};
        for (const [key, value] of Object.entries((choice.properties ?? {}) as JsonSchema)) {
            members[key] = full(value as JsonSchema, `${at}/${escapeKey(key)}`, round);
        }
        if (isObject(choice.additionalProperties)) {
            members[mapKey(at)] = full(choice.additionalProperties, `${at}/*`, round);
        }
        return members;
    }
    const offered = values(choice, at);
    // An unchecked value is once a scalar and once an object.
    if (shapeOf(choice).type === "any") return round % 2 === 0 ? offered[0] : offered.at(-1);
    return offered[0];
}

/**
 * Project files, by name, that together hold every accepted path in each of
 * its types: `current-*` with today's settings, `older-*` with older spellings.
 */
export function projectFiles(): Record<string, Document> {
    const files: Record<string, Document> = {};
    let older = 0;
    for (const [generation, root] of generations().entries()) {
        const rounds = Math.max(...[...collect(root).values()].map((choices) => choices.length));
        for (let round = 0; round < rounds; round++) {
            const name = generation === 0 ? `current-${round + 1}` : `older-${++older}`;
            files[`${name}.json`] = full(root, "", round) as Document;
        }
    }
    return files;
}

/** The generated files by name. */
export function outputs(): Record<string, string> {
    const lines = acceptedPaths().map((entry) => `  ${JSON.stringify(entry)}`);
    const files: Record<string, string> = { "paths.json": `[\n${lines.join(",\n")}\n]\n` };
    for (const [name, file] of Object.entries(projectFiles())) {
        files[name] = `${JSON.stringify(file, null, 2)}\n`;
    }
    return files;
}

if (import.meta.main) {
    for (const [name, content] of Object.entries(outputs())) {
        await writeIfChanged(path.join(OUTPUT_DIR, name), content);
        console.log(path.join(OUTPUT_DIR, name));
    }
}
