import { describe, expect, test } from "bun:test";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { loadPluginConfigDetailed } from "../src/config/index";
import { createTestTempDirFromPath } from "../src/shared/test-temp-dir";
import { type AcceptedPath, OUTPUT_DIR, outputs } from "./project-settings-paths";

const generated = outputs();
const paths = JSON.parse(generated["paths.json"] ?? "") as AcceptedPath[];
const files = Object.entries(generated)
    .filter(([name]) => name !== "paths.json")
    .map(([name, content]) => ({ name, document: JSON.parse(content) as unknown }));

/** Load `document` as a project's file, with no user file beside it. */
function load(document: unknown) {
    const project = createTestTempDirFromPath(join(tmpdir(), "mc-project-settings-"));
    const config = createTestTempDirFromPath(join(tmpdir(), "mc-project-settings-user-"));
    mkdirSync(join(project, ".cortexkit"), { recursive: true });
    writeFileSync(join(project, ".cortexkit", "magic-context.jsonc"), JSON.stringify(document));
    const previous = process.env.XDG_CONFIG_HOME;
    process.env.XDG_CONFIG_HOME = config;
    try {
        const loaded = loadPluginConfigDetailed(project, false);
        const { configWarnings, ...settings } = loaded.config;
        return {
            outcome: loaded.loadOutcome,
            recovered: loaded.recoveredFieldPaths,
            // The temporary folder's name differs between two loads.
            reaction: JSON.stringify([settings, configWarnings]).replaceAll(project, ""),
        };
    } finally {
        if (previous === undefined) delete process.env.XDG_CONFIG_HOME;
        else process.env.XDG_CONFIG_HOME = previous;
    }
}

/** The types that values at `path` have in the generated files. */
function typesAt(path: string): Set<string> {
    const parts = path.split("/").slice(1);
    let values = files.map((file) => file.document);
    let at = "";
    for (const part of parts) {
        const parent = at;
        values = values.flatMap((value): unknown[] => {
            if (Array.isArray(value)) return part === "[]" ? value : [];
            if (typeof value !== "object" || value === null || part === "[]") return [];
            const members = value as Record<string, unknown>;
            if (part !== "*") {
                const key = part.replaceAll("~1", "/").replaceAll("~0", "~");
                return Object.hasOwn(members, key) ? [members[key]] : [];
            }
            const named = new Set(
                paths
                    .filter((entry) => entry.path.startsWith(`${parent}/`))
                    .map((entry) => entry.path.slice(parent.length + 1).split("/")[0]),
            );
            return Object.entries(members)
                .filter(([key]) => !named.has(key))
                .map(([, member]) => member);
        });
        at = `${at}/${part}`;
    }
    return new Set(values.map((value) => (Array.isArray(value) ? "array" : typeof value)));
}

describe("the settings the plugin accepts in a project file", () => {
    test("the checked-in list and files are what the generator writes (run `bun packages/plugin/scripts/project-settings-paths.ts` if this fails)", () => {
        for (const [name, content] of Object.entries(generated)) {
            expect(readFileSync(join(OUTPUT_DIR, name), "utf-8"), name).toBe(content);
        }
    });

    test("the list has settings of every origin and depth", () => {
        const find = (path: string) => paths.find((entry) => entry.path === path);
        const types = (path: string) => find(path)?.shapes.map((shape) => shape.type);
        expect(types("/protected_tokens")).toEqual(["integer"]);
        expect(types("/execute_threshold_percentage")).toEqual(["number", "object"]);
        expect(types("/cache_ttl")).toEqual(["string", "object"]);
        expect(types("/dreamer/tasks")).toEqual(["object", "array"]);
        expect(types("/historian/opencode/fallback_models/[]")).toEqual(["string", "object"]);
        expect(find("/transform_mode")?.stripped).toBeUndefined();
        expect(find("/allow_home_project")?.stripped).toBe(true);
        expect(find("/embedding/endpoint")?.stripped).toBe(true);
        expect(find("/embedding/model")?.stripped).toBeUndefined();
        // The filter removes these before the strict schema of the block sees them.
        expect(find("/dreamer/opencode/prompt")).toMatchObject({
            outside_schema: true,
            stripped: true,
        });
        expect(find("/rerank/provider")?.stripped).toBeUndefined();
        expect(find("/no-such-setting")).toBeUndefined();
    });

    test("the generated files hold every path in every type it takes", () => {
        const missing = paths.flatMap(({ path, shapes }) => {
            const found = typesAt(path);
            return shapes
                .map(({ type }) => (type === "integer" ? "number" : type))
                .filter((type) => (type === "any" ? found.size === 0 : !found.has(type)))
                .map((type) => `${path}: ${type}`);
        });
        expect(missing).toEqual([]);
    });

    test("the plugin loads the generated files without dropping a setting as invalid", () => {
        for (const { name, document } of files) {
            const { outcome, recovered } = load(document);
            expect({ name, outcome, recovered }).toEqual({ name, outcome: "ok", recovered: [] });
        }
    });

    test("the loader reacts to every setting listed beside the schema", () => {
        const silent = load({}).reaction;
        // A setting nobody ever read changes nothing, so a reaction means the loader knows the key.
        expect(load({ "no-such-setting": "text" }).reaction).toBe(silent);
        const isGroup = (path: string) => paths.some((other) => other.path.startsWith(`${path}/`));
        const ignored = paths
            .filter((entry) => entry.outside_schema && !isGroup(entry.path))
            .filter(({ examples }) =>
                examples.every((example) => load(example).reaction === silent),
            );
        expect(ignored.map((entry) => entry.path)).toEqual([]);
        expect(load({ dreamer: { task_timeout_minutes: 20 } }).outcome).toBe("schema-recovery");
    });
});
