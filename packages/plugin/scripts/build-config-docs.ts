#!/usr/bin/env bun
/**
 * Generates the docs-site configuration reference page from the Zod config
 * schema — the same single source of truth as build-schema.ts, so the rendered
 * docs can never drift from runtime validation.
 *
 * Walks the JSON Schema produced by buildSchema() (draft-7, input shape) and
 * emits one Markdown section per top-level key with a table of leaf fields:
 * dotted path, type, default, and the `.describe()` text.
 *
 * Run: bun packages/plugin/scripts/build-config-docs.ts
 * Output: packages/docs/src/content/docs/reference/configuration.md and the
 * live-key block in CONFIGURATION.md
 */

import * as path from "node:path";
import { buildSchema } from "./build-schema";

type JsonSchema = {
    type?: string | string[];
    description?: string;
    "x-mc-live-reload"?: boolean;
    default?: unknown;
    enum?: unknown[];
    properties?: Record<string, JsonSchema>;
    additionalProperties?: JsonSchema | boolean;
    anyOf?: JsonSchema[];
    oneOf?: JsonSchema[];
    items?: JsonSchema;
    minimum?: number;
    maximum?: number;
};

interface LeafRow {
    path: string;
    type: string;
    def: string;
    description: string;
    live?: boolean;
}

// Type labels use a bare " | " between union members; the table renderer
// escapes cells exactly once (escapeCell). Escaping here as well produced
// "\\|" in the markdown, which renders as a literal backslash followed by a
// cell separator and silently pushed every union-typed row's description out
// of the table on the published site.
function typeLabel(s: JsonSchema): string {
    if (s.enum) return s.enum.map((v) => `\`${JSON.stringify(v)}\``).join(" | ");
    const variants = s.anyOf ?? s.oneOf;
    if (variants) {
        const labels = variants.map(typeLabel);
        return [...new Set(labels)].join(" | ");
    }
    if (s.type === "array") return `${s.items ? typeLabel(s.items) : "unknown"}[]`;
    if (s.type === "object" && s.additionalProperties && s.additionalProperties !== true) {
        return `map<string, ${typeLabel(s.additionalProperties as JsonSchema)}>`;
    }
    if (Array.isArray(s.type)) return s.type.join(" | ");
    let label = s.type ?? "unknown";
    if (s.minimum !== undefined || s.maximum !== undefined) {
        const lo = s.minimum !== undefined ? `${s.minimum}` : "";
        const hi = s.maximum !== undefined ? `${s.maximum}` : "";
        label += ` (${lo}–${hi})`;
    }
    return label;
}

function defaultLabel(s: JsonSchema): string {
    if (s.default === undefined) return "—";
    return `\`${JSON.stringify(s.default)}\``;
}

// Descriptions are prose, not code spans, so a pair of asterisks (two
// `provider/*` mentions in one sentence) renders as emphasis and the
// asterisks vanish from the published table.
function escapeCell(text: string): string {
    return text.replaceAll("|", "\\|").replaceAll("*", "\\*").replaceAll("\n", " ").trim();
}

/** Flattens nested object properties into dotted-path leaf rows. */
function collectLeaves(schema: JsonSchema, prefix: string, rows: LeafRow[]): void {
    const props = schema.properties;
    if (!props || Object.keys(props).length === 0) {
        rows.push({
            path: prefix,
            type: typeLabel(schema),
            def: defaultLabel(schema),
            description: schema.description ?? "",
            live: schema["x-mc-live-reload"] === true,
        });
        return;
    }
    for (const [key, child] of Object.entries(props)) {
        const childPath = prefix ? `${prefix}.${key}` : key;
        // Objects with their own properties recurse; everything else is a leaf.
        if (child.properties && Object.keys(child.properties).length > 0) {
            // Emit a group row when the object itself carries a description.
            if (child.description) {
                rows.push({
                    path: childPath,
                    type: "object",
                    def: "—",
                    description: child.description,
                });
            }
            collectLeaves(child, childPath, rows);
        } else {
            rows.push({
                path: childPath,
                type: typeLabel(child),
                def: defaultLabel(child),
                description: child.description ?? "",
                live: child["x-mc-live-reload"] === true,
            });
        }
    }
}

// `outro` is prose rendered after the section's table, for guidance that
// belongs to the section as a whole rather than to one key.
const SECTION_ORDER: Array<{ keys: string[]; title: string; intro: string; outro?: string }> = [
    {
        keys: [
            "enabled",
            "allow_home_project",
            "language",
            "auto_update",
            "keep_subagents",
            "todowrite",
            "mural",
        ],
        title: "Top-level switches",
        intro: "Global on/off switches for the plugin and its agent-facing surface.",
    },
    {
        keys: ["prompt_surface"],
        title: "Prompt surface",
        intro: "Select the full or light built-in prompt preset. Model routes use the same progressive lookup walk as `cache_ttl`, with literal case-sensitive `provider/model` keys and the `provider/*` wildcard; guidance and tool-description overrides are user-level only.",
    },
    {
        keys: [
            "cache_ttl",
            "output_reserve",
            "execute_threshold_percentage",
            "execute_threshold_tokens",
            "protected_tokens",
            "protected_tags",
            "clear_reasoning_age",
            "keep_reasoning_tokens",
            "history_budget_percentage",
        ],
        title: "Context management",
        intro: "When and how aggressively Magic Context manages the session's context window. Per-model keys accept `provider/model` map form where noted.",
        outro: "If `cache_ttl` is shorter than the provider's real cache lifetime (for example, a locally hosted model whose prefix cache doesn't expire), idle expiry rebuilds the prompt onto a cache that is still warm and pays for the rewrite for nothing. Set `cache_ttl` to match the provider, or to `\"never\"` for a cache that doesn't expire.",
    },
    {
        keys: ["profile", "profiles"],
        title: "Model profiles",
        intro: "Named user-owned model-selection overlays. A project may select a profile name but cannot define or alter profile contents.",
    },
    {
        keys: ["historian", "historian_timeout_ms", "commit_cluster_trigger"],
        title: "Historian",
        intro: "The background agent that condenses old conversation into compact history.",
    },
    {
        keys: ["memory", "embedding"],
        title: "Memory & recall",
        intro: "Durable project memory, semantic search, and recall features. OpenAI-compatible instruction-tuned embedding families receive their documented query instruction automatically because those models were trained to distinguish retrieval queries from passages; plain local encoders remain unchanged. Query instructions affect only live search vectors, not stored vectors, so changing `embedding.query_instruction` does not re-embed the corpus. A non-empty `embedding.document_prefix` does affect stored vectors and therefore changes the embedding identity.",
    },
    {
        keys: ["rerank"],
        title: "Explicit search reranking",
        intro: `Reranking reuses the existing prose-query gate, candidate preparation and stable score sorting for explicit \`ctx_search\` on OpenCode and Pi. Automatic per-turn search hints never call a reranker. With no block configured, local Synapse remains the default.

Hosted reranking sends retrieved text to a user-chosen service. Put this block in user config beside \`embedding\` (it is independent of the embedding provider):

\`\`\`jsonc
"rerank": {
  "provider": "remote",
  "endpoint": "https://api.cohere.com/v2",
  "model": "rerank-v3.5",
  "api_key": "{env:RERANK_API_KEY}",
  "timeout_ms": 1500,
  "top_n": 20
}
\`\`\`

The client posts to \`<endpoint>/rerank\` with \`{model, query, documents}\` and reads \`[{index, relevance_score}]\` rows from \`results\` (Cohere, OpenRouter and Jina) or \`data\` (Voyage). Prefix the base URL with \`tei+\` for Hugging Face TEI: \`{query, texts}\` in and \`[{index, score}]\` out. API keys are sent as Bearer tokens; user-level \`{env:NAME}\` and \`{file:path}\` expansion follows the embedding configuration rules.

Each document uses the existing location/title/body recipe, truncated at a UTF-8 character boundary to 1024 bytes. At most 20 documents are allowed per request; larger batches are refused, never split. \`top_n\` caps the fused candidate pool, and the wire request asks for all submitted scores. Scores must cover each document index exactly once and be finite; ties retain candidate order. Any failure preserves the original unreranked order, adds one short skip reason to the tool result, and never falls back to Synapse while remote is configured.

Project config may only set \`"rerank": {"provider": "off"}\`. Project routing, credentials and limits are stripped with a warning, and project \`{env:}\` / \`{file:}\` tokens never expand. Changes require a host restart. The dashboard currently requires its raw JSONC editor for this block.`,
    },
    {
        keys: ["dreamer"],
        title: "Background agents",
        intro: "Off-hours maintenance through Dreamer. Unknown task names under `dreamer.tasks` are ignored with a warning; valid schedules in the same file still apply.",
        outro: "On Pi and Oh My Pi, historian and dreamer models, including `fallback_models` and per-task model overrides, must use provider names that host serves. `opencode/*` models are served only by OpenCode's own provider, so Pi and Oh My Pi drop them at startup and log `dropping Pi model not found: <model>`. If every fallback is an `opencode/*` model, only the primary model is left. To see valid names, run `omp models` on Oh My Pi or `pi --list-models` on Pi. `/ctx-status` warns when a dreamer task or the historian has no usable model left.\n\nWhen the historian or the dreamer has `fallback_models` and a provider refuses a model with a time to retry after (a used-up quota window, for example), later background runs skip that model until then and start on the next one in the list. A restart clears this. It works on OpenCode 1 and on OpenCode 2.2 or newer; Pi and older OpenCode 2 versions don't pass that time to plugins, so runs there fall back as before.",
    },
    {
        keys: [
            "temporal_awareness",
            "caveman_text_compression",
            "system_prompt_injection",
            "sqlite",
            "storage",
        ],
        title: "Advanced",
        intro: "Behavior tuning most installs never need to touch.",
        outro: "On Unix, Magic Context makes its data folder owner-only by default. If the data folder is a symbolic link, Magic Context follows it and makes the whole target folder private (`0700` for directories and `0600` for files, which removes file execute bits), leaving links inside it alone. It does this only if the target is not a filesystem root, your home folder, or a mount point, and every top-level entry belongs to Magic Context (`.DS_Store` is ignored). Otherwise other programs or people may need that folder, so Magic Context makes only its own files and folders in it private and leaves the folder itself and everything else as they are. Other accounts can then still open the folder and see the file names; `doctor` says so. To close the folder too, close every host and move the store to a folder of its own. Turning off `storage.enforce_private_permissions` skips startup permission tightening even for a linked folder.",
    },
];

function describeForReference(row: LeafRow): string {
    if (row.path !== "execute_threshold_percentage") return row.description;
    const formatDetails = row.description.indexOf(" Number or per-model object");
    if (formatDetails === -1) {
        throw new Error(
            "Expected execute_threshold_percentage format details after its behavior description",
        );
    }
    const note =
        "A primary session rewrites the prompt by itself on an execute pass only when no summary can come and the queued drops are worth at least 2% of the usable window, or on the third execute pass in a row that held them.";
    return `${row.description.slice(0, formatDetails)} ${note}${row.description.slice(formatDetails)}`;
}

function renderTable(rows: LeafRow[]): string {
    const header = "| Key | Type | Default | Description |\n|---|---|---|---|";
    const body = rows
        .map(
            (r) =>
                 `| \`${r.path}\`${r.live ? " **Live**" : ""} | ${escapeCell(r.type)} | ${escapeCell(r.def)} | ${escapeCell(describeForReference(r))} |`,
        )
        .join("\n");
    return `${header}\n${body}`;
}

// Developer-only keys excluded from the public reference. They stay in the
// generated JSON schema (so editors validate them) but are not user-facing
// features; documenting them would invite support questions about internal
// tooling that requires a local daemon setup users do not have.
const DEV_ONLY_KEYS = new Set<string>([
    "shadow_embedding",
    // Unsupported until the fleet stack ships publicly: activating it requires a
    // subc daemon no public install has, and documenting it would let the dev
    // gate calcify into a de-facto public mode before the cutover release.
    "transform_mode",
]);

export function buildConfigDocs(): string {
    const schema = buildSchema() as JsonSchema;
    const props = schema.properties ?? {};

    const covered = new Set<string>(["$schema", ...DEV_ONLY_KEYS]);
    const sections: string[] = [];

    for (const section of SECTION_ORDER) {
        const rows: LeafRow[] = [];
        for (const key of section.keys) {
            const child = props[key];
            if (!child) continue;
            covered.add(key);
            if (child.properties && Object.keys(child.properties).length > 0) {
                if (child.description) {
                    rows.push({
                        path: key,
                        type: "object",
                        def: "—",
                        description: child.description,
                    });
                }
                collectLeaves(child, key, rows);
            } else {
                rows.push({
                    path: key,
                    type: typeLabel(child),
                    def: defaultLabel(child),
                    description: child.description ?? "",
                    live: child["x-mc-live-reload"] === true,
                });
            }
        }
        if (rows.length > 0) {
            const outro = section.outro ? `\n\n${section.outro}` : "";
            sections.push(
                `## ${section.title}\n\n${section.intro}\n\n${renderTable(rows)}${outro}`,
            );
        }
    }

    // Drift guard: any top-level schema key not covered by SECTION_ORDER lands
    // in a trailing section so new config fields are never silently missing
    // from the docs (and the parity test can assert coverage).
    const uncovered = Object.keys(props).filter((k) => !covered.has(k));
    if (uncovered.length > 0) {
        const rows: LeafRow[] = [];
        for (const key of uncovered) {
            collectLeaves(props[key] as JsonSchema, key, rows);
        }
        sections.push(`## Other\n\n${renderTable(rows)}`);
    }

    return `---
title: Configuration
description: Every magic-context.jsonc key, with types, defaults, and where to put the file.
---

<!-- GENERATED FILE — do not edit. Source of truth is the Zod schema in
    packages/plugin/src/config/schema/magic-context.ts; regenerate with
    \`bun packages/plugin/scripts/build-config-docs.ts\`. -->

Magic Context reads \`magic-context.jsonc\` (or \`.json\`) from one shared CortexKit location across OpenCode, Pi, and OMP. Project config overrides user config, key by key. Prompt-surface routing is shared by all three harnesses; project config may select \`default\` and \`models\`, while \`guidance_override_path\` and \`tool_descriptions\` are stripped at the project trust boundary.

- **Project** — \`<project>/.cortexkit/magic-context.jsonc\`
- **User-wide** — \`~/.config/cortexkit/magic-context.jsonc\`

Upgrading from an earlier version moves your existing config here automatically on first run (a \`.MOVED_READPLEASE\` breadcrumb is left at the old per-harness path).

## Changing config without a restart

Keys marked **Live** apply from the next historian or dreamer run (or dream-timer tick); a run already in progress keeps its original settings. Everything else requires a host restart. If a changed file is malformed, the last good configuration stays active and /ctx-status reports the error.

Add the schema line for editor validation and autocomplete:

\`\`\`jsonc
{
  "$schema": "https://raw.githubusercontent.com/cortexkit/magic-context/master/assets/magic-context.schema.json"
}
\`\`\`

:::note
Project-level configs cannot use \`{env:VAR}\` / \`{file:path}\` expansion. A cloned repository also cannot set \`output_reserve\`, \`sqlite.*\`, \`storage.enforce_private_permissions\`, \`embedding.query_instruction\`, \`embedding.document_prefix\`, hidden-agent prompts/permissions, \`historian.model\`, or \`historian.fallback_models\`. Profile definitions in \`profiles\` are user-level only; a project may set only \`profile\` to choose a named user profile. Project \`execute_threshold_percentage\` / \`execute_threshold_tokens\` may only RAISE thresholds relative to the user's effective settings (a repo may delay compaction, not make it happen earlier). Project \`protected_tokens\` may likewise only raise the effective user/default protection floor. Dreamer model/schedule/task tuning and \`memory.enabled\` remain allowed project overrides.
:::

${sections.join("\n\n")}
`;
}

export function buildGitHubLiveKeys(current: string): string {
    const schema = buildSchema() as JsonSchema;
    const rows: LeafRow[] = [];
    collectLeaves(schema, "", rows);
    const lines = rows
        .filter((row) => row.live)
        .map((row) => `- \`${row.path}\``);
    const start = "<!-- LIVE-CONFIG-KEYS-START -->";
    const end = "<!-- LIVE-CONFIG-KEYS-END -->";
    const before = current.indexOf(start);
    const after = current.indexOf(end, before + start.length);
    if (before < 0 || after < 0) throw new Error("GitHub live-key block is missing");
    const existing = current.slice(before + start.length, after);
    // Keep explanatory rows that are not bare live-key bullets alongside generated keys.
    const annotated = existing.split("\n").filter((line) => /^- `[^`]+` \S/.test(line));
    return (
        current.slice(0, before + start.length) +
        "\n" +
        [...lines, ...annotated].sort().join("\n") +
        "\n" +
        current.slice(after)
    );
}

async function main() {
    const rootDir = path.resolve(import.meta.dir, "..", "..", "..");
    const outputPath = path.join(
        rootDir,
        "packages",
        "docs",
        "src",
        "content",
        "docs",
        "reference",
        "configuration.md",
    );
    await Bun.write(outputPath, buildConfigDocs());
    console.log(`✓ Config reference generated: ${outputPath}`);
    const githubPath = path.join(rootDir, "CONFIGURATION.md");
    await Bun.write(githubPath, buildGitHubLiveKeys(await Bun.file(githubPath).text()));
    console.log(`✓ GitHub live keys generated: ${githubPath}`);
}

if (import.meta.main) {
    void main();
}
