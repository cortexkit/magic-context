/**
 * Builds the pinned `tool.catalog` request/response fixtures for the Rust tests.
 *
 * Run from the repository root:
 *
 *   bun crates/mc-module/gen/gen-tool-catalog.ts          # write the files
 *   bun crates/mc-module/gen/gen-tool-catalog.ts --check  # fail if any file differs
 *
 * The payloads are built from the one definition the Rust module also serves
 * from: `crates/mc-module/assets/tool_catalog_v1.json` (tools, argument-schema
 * structures, descriptions, parameter descriptions and the guidance texts) and
 * the two `tools-only` texts beside it (`catalog_tools_only.txt`,
 * `catalog_tools_only_light.txt`). The texts are templates; `renderText` below
 * is the reference renderer, and the module's `catalog.rs` renders them
 * the same way, so generated responses and runtime responses share one contract.
 *
 * Both modes also check what the payloads promise:
 *
 * - the five shared tools' descriptions and parameter descriptions equal the
 *   plugin's shipped strings; the module-only `ctx_keep` tool is checked against
 *   its asset definition;
 * - guidance templates match the plugin's `buildMagicContextSection` for every
 *   input combination, apart from the module-only keep reminder, and every live
 *   guidance asset is covered by the catalog text revision;
 * - every capability tag passes the tool-provider role's tag check, and
 *   `system_text.tool_names` matches the sorted, deduplicated Magic Context
 *   served tool names whenever system_text is present;
 * - `ctx_reduce` keeps its frozen name and structural schema;
 * - this file's JCS and schema-digest code reproduces the canonical JSON and
 *   schema hashes published in the commons role-contract and prefrontal fetch-plan
 *   test vectors. The generator reads those repositories with `git show` at pinned
 *   commits. They are looked up next to this repository's main checkout, or at
 *   `MC_CATALOG_COMMONS_REPO` and `MC_CATALOG_PREFRONTAL_REPO`; when one is missing,
 *   the run says so and skips that cross-check.
 *
 * Besides the example payloads it writes
 * `crates/mc-module/testdata/tool-catalog-guidance-matrix.json`: the digest of
 * every guidance text for every combination of config inputs, which the Rust
 * module's tests render and compare, so both renderers stay byte-identical.
 *
 * This is a fixture generator. Nothing in the plugin or the module imports it.
 */

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
	existsSync,
	mkdirSync,
	readdirSync,
	readFileSync,
	writeFileSync,
} from "node:fs";
import { dirname, join } from "node:path";

import { renderCatalogText } from "../../../packages/plugin/scripts/catalog-guidance.fixture";
import { buildPrimaryLanguageDirective } from "../../../packages/plugin/src/agents/language-directive";
import { buildMagicContextSection } from "../../../packages/plugin/src/agents/magic-context-prompt";
import { CTX_EXPAND_DESCRIPTION } from "../../../packages/plugin/src/tools/ctx-expand/constants";
import { CTX_MEMORY_DESCRIPTION } from "../../../packages/plugin/src/tools/ctx-memory/constants";
import { CTX_NOTE_DESCRIPTION } from "../../../packages/plugin/src/tools/ctx-note/constants";
import { CTX_REDUCE_DESCRIPTION } from "../../../packages/plugin/src/tools/ctx-reduce/constants";
import { resolvePromptSurface } from "../../../packages/plugin/src/shared/prompt-surface";
import { CTX_SEARCH_DESCRIPTION } from "../../../packages/plugin/src/tools/ctx-search/constants";
import {
	CTX_EXPAND_LIGHT_DESCRIPTION,
	CTX_MEMORY_LIGHT_DESCRIPTION,
	CTX_NOTE_LIGHT_DESCRIPTION,
	CTX_REDUCE_LIGHT_DESCRIPTION,
	CTX_SEARCH_LIGHT_DESCRIPTION,
} from "../../../packages/plugin/src/tools/light-descriptions";
import {
	FULL_PARAMETER_DESCRIPTIONS,
	LIGHT_PARAMETER_DESCRIPTIONS,
} from "../../../packages/plugin/src/tools/parameter-descriptions";

export type Json =
	| null
	| boolean
	| number
	| string
	| Json[]
	| { [key: string]: Json };
export type JsonObject = { [key: string]: Json };
type Surface = "full" | "light";
type ToolId =
	| "ctx_keep"
	| "ctx_reduce"
	| "ctx_expand"
	| "ctx_note"
	| "ctx_memory"
	| "ctx_search";

/** Role presets; the request's composition.compaction selects compaction independently. */
const PRESETS = ["head", "worker", "reader"] as const;
type Preset = (typeof PRESETS)[number];
/**
 * Every preset the module serves, as a preset-less answer lists them. The
 * module also serves `dreamer`, a dreamer child's text item that carries its
 * own text and gets no tools; no fixture here requests it, so it is only
 * listed.
 */
const LISTED_PRESETS = [...PRESETS, "dreamer"] as const;

const TOOL_PARAMS = new Set([
	"scope",
	"tool_descs",
	"exclude",
	"behavior",
	"model",
]);
const TEXT_PARAMS = new Set(["surface", "model"]);

/** Magic Context's daemon-registered module id (crates/mc-module/src/lib.rs, DEFAULT_MODULE_ID). */
const MODULE_ID = "magic-context";

/**
 * `ctx_reduce`'s name and structural schema are frozen for v1. Stamping marks
 * tagged conversation items as no longer needed so compaction can clear them
 * later. The Claude Code gateway permits stamping only for a tool with this
 * exact name and schema. Any name or schema change must ship with matching
 * gateway support; otherwise Claude Code can no longer stamp items.
 */
const FROZEN_CTX_REDUCE_SCHEMA_DIGEST =
	"69c7dd3393dc8af19386eb80f849df7a1943126bfe1a14769bfff1182b88abf6";

/**
 * The unprefixed capability tags the tool-provider role defines
 * (`DEFINED_CAPABILITY_TAGS` in commons' cortexkit-role-tool-provider 0.4.3).
 * The cross-check below compares this list with the crate's.
 */
const DEFINED_CAPABILITY_TAGS = [
	"shell.exec/v1",
	"code.read/v1",
	"code.edit/v1",
	"code.search/v1",
	"code.files/v1",
	"code.outline/v1",
	"code.callgraph/v1",
	"code.diagnostics/v1",
	"browser.use/v1",
	"computer.use/v1",
];

/**
 * A port of `check_capability_tag` from cortexkit-role-tool-provider 0.4.3:
 * a tag is one of the defined unprefixed tags, or `<namespace>:<name>/v<N>`
 * with a namespace of lowercase letters and digits in `-`-separated words, a
 * name of `.`-separated words of lowercase letters, digits and `_`, and a
 * version with no leading zero. Returns the problem, or null for a good tag.
 */
export function capabilityTagProblem(tag: string): string | null {
	const colon = tag.indexOf(":");
	if (colon < 0) {
		return DEFINED_CAPABILITY_TAGS.includes(tag)
			? null
			: "undefined unprefixed tag";
	}
	const namespace = tag.slice(0, colon);
	const rest = tag.slice(colon + 1);
	if (namespace === "") return "empty namespace";
	if (!namespace.split("-").every((word) => /^[a-z0-9]+$/.test(word))) {
		return "malformed namespace";
	}
	const versionAt = rest.lastIndexOf("/v");
	if (versionAt < 0) return "malformed name";
	const name = rest.slice(0, versionAt);
	const version = rest.slice(versionAt + 2);
	if (!/^[1-9][0-9]*$/.test(version)) return "malformed name";
	if (!name.split(".").every((word) => /^[a-z0-9_]+$/.test(word)))
		return "malformed name";
	return null;
}

const REPO_ROOT = join(
	dirname(new URL(import.meta.url).pathname),
	"..",
	"..",
	"..",
);
const ASSETS = join(REPO_ROOT, "crates/mc-module/assets");

/** One tool as the shared definition declares it. */
interface ToolDefinition {
	name: ToolId;
	/** Module-owned capability tags, all namespaced as `magic-context:*`. */
	capabilities: string[];
	/** App display metadata; there is deliberately no agent-facing guide text. */
	capability_guide: { title: string; summary: string };
	/**
	 * Hooks may add text before or after a Magic Context result but never
	 * replace it: ctx_expand and ctx_search return archived conversation and
	 * memories, and the guidance tells the model to trust that content as the
	 * exact record.
	 */
	result_ops: string[];
	semantics: number;
	/**
	 * Served under `scope: read`: the tool writes no project data (memories,
	 * notes). Stamping with ctx_reduce only changes what this session's model sees.
	 */
	read_scope: boolean;
	/**
	 * Marked `read_only` in the catalog: a fork call (one carrying the role's
	 * `fork_id`) to the tool changes nothing anyone can observe. Absent means
	 * unmarked, and the catalog then omits the member.
	 */
	read_only?: boolean;
	/** The argument schema without descriptions; property order never affects a digest. */
	structure: JsonObject;
}

interface Definition {
	format: string;
	/** Catalog order: the plugin's single list of ctx_* tools (ACTIVE_TOOL_IDS). */
	tools: ToolDefinition[];
	preset_tools: Record<
		"compacting" | "not_compacting",
		Record<Preset, ToolId[]>
	>;
	preset_aliases: Record<string, Preset>;
	descriptions: Record<Surface, Record<ToolId, string>> & {
		not_compacting: Record<Surface, Partial<Record<ToolId, string>>>;
	};
	parameter_descriptions: Record<
		Surface,
		Record<ToolId, Record<string, string>>
	>;
	/** Guidance templates and the fragments they include, by name (see `renderText`). */
	texts: Record<string, string>;
	language_names: Record<string, string>;
}

const DEFINITION_FORMAT = "magic-context/tool-catalog-definition/1";

function loadDefinition(): Definition {
	const definition = JSON.parse(
		readFileSync(join(ASSETS, "tool_catalog_v1.json"), "utf8"),
	) as Definition;
	if (definition.format !== DEFINITION_FORMAT) {
		throw new Error(`tool_catalog_v1.json has format ${definition.format}`);
	}
	// The tools-only texts are their own assets so they read as plain text.
	definition.texts["tools_only/full"] = readFileSync(
		join(ASSETS, "catalog_tools_only.txt"),
		"utf8",
	);
	definition.texts["tools_only/light"] = readFileSync(
		join(ASSETS, "catalog_tools_only_light.txt"),
		"utf8",
	);
	return definition;
}

const DEFINITION = loadDefinition();
const TOOL_ORDER: readonly ToolId[] = DEFINITION.tools.map((tool) => tool.name);
const TOOL_DEFINITIONS = new Map<string, ToolDefinition>(
	DEFINITION.tools.map((tool) => [tool.name, tool]),
);
const FULL_DESCRIPTIONS = DEFINITION.descriptions.full;
const LIGHT_DESCRIPTIONS = DEFINITION.descriptions.light;

function toolDefinition(tool: ToolId): ToolDefinition {
	const definition = TOOL_DEFINITIONS.get(tool);
	if (!definition) throw new Error(`the definition has no tool ${tool}`);
	return definition;
}

// ── Guidance templates ───────────────────────────────────────────────────

/** The config switches a guidance template may test. */
interface TextFlags {
	memory: boolean;
	dreamer: boolean;
	caveman: boolean;
	language: boolean;
}

/** Render through the same fixture evaluator the plugin parity tests use. */
export function renderText(
	name: string,
	flags: TextFlags,
	values: Record<string, string>,
	texts: Record<string, string> = DEFINITION.texts,
): string {
	return renderCatalogText(name, flags, values, texts);
}

/** The guidance inputs a text varies by, as the catalog resolves them. */
interface TextInputs {
	memory: boolean;
	dreamer: boolean;
	caveman: boolean;
	language: string | null;
	surface: Surface;
}

function renderVariant(
	variant:
		| "primary/reduce"
		| "primary/no_reduce"
		| "subagent"
		| "tools_only"
		| "head/reduce"
		| "head/no_reduce"
		| "worker",
	inputs: TextInputs,
	override?: string,
): string {
	const directive = buildPrimaryLanguageDirective(inputs.language ?? undefined);
	const flags: TextFlags = {
		memory: inputs.memory,
		dreamer: inputs.dreamer,
		caveman: inputs.caveman,
		language: directive !== "",
	};
	const values: Record<string, string> = { language_directive: directive };
	if (override !== undefined && variant.startsWith("primary/")) {
		return renderText("override", flags, { ...values, override });
	}
	return renderText(`${variant}/${inputs.surface}`, flags, values);
}

/**
 * Parameter descriptions that differ because the module's arguments differ.
 * All other parameters of the five shared tools match the plugin's strings.
 */
const MODULE_ONLY_PARAMETERS: Partial<Record<ToolId, readonly string[]>> = {
	ctx_expand: ["offset"],
	ctx_memory: ["action", "content", "category", "ids", "level", "offset"],
	// The module requires `content` on every call; the 0.49-line plugins don't, so the descriptions differ on purpose.
	ctx_note: ["content"],
};

/**
 * Tools whose description differs on purpose. The plugin's `ctx_memory` has a
 * fixed list of categories; the module's come from the chat's memory profile,
 * and the prompt names them.
 */
const MODULE_ONLY_DESCRIPTIONS: readonly string[] = ["ctx_memory"];

/** Tool descriptions by surface, without the module-only ones. */
function withoutModuleOnlyDescriptions(bySurface: Json): Json {
	const surfaces = bySurface as Record<string, Record<string, Json>>;
	return Object.fromEntries(
		Object.entries(surfaces).map(([surface, tools]) => [
			surface,
			Object.fromEntries(
				Object.entries(tools).filter(
					([tool]) => !MODULE_ONLY_DESCRIPTIONS.includes(tool),
				),
			),
		]),
	) as Json;
}

/** Parameter descriptions by surface and tool, without the module-only ones. */
function withoutModuleOnlyParameters(bySurface: Json): Json {
	const surfaces = bySurface as Record<
		string,
		Record<string, Record<string, Json>>
	>;
	return Object.fromEntries(
		Object.entries(surfaces).map(([surface, tools]) => [
			surface,
			Object.fromEntries(
				Object.entries(tools).map(([tool, params]) => {
					const own = MODULE_ONLY_PARAMETERS[tool as ToolId] ?? [];
					return [
						tool,
						Object.fromEntries(
							Object.entries(params).filter(([param]) => !own.includes(param)),
						),
					];
				}),
			),
		]),
	) as Json;
}

/**
 * Check the definition against the plugin's shipped strings: descriptions and
 * parameter descriptions are equal, apart from the module-only parameters
 * above, and every text the plugin's builder makes is what the definition
 * renders for the same inputs. The tools-only texts have no plugin
 * counterpart.
 */
function checkDefinitionMatchesPlugin(): void {
	const plugin = {
		descriptions: {
			full: {
				ctx_reduce: CTX_REDUCE_DESCRIPTION,
				ctx_expand: CTX_EXPAND_DESCRIPTION,
				ctx_note: CTX_NOTE_DESCRIPTION,
				ctx_memory: CTX_MEMORY_DESCRIPTION,
				ctx_search: CTX_SEARCH_DESCRIPTION,
			},
			light: {
				ctx_reduce: CTX_REDUCE_LIGHT_DESCRIPTION,
				ctx_expand: CTX_EXPAND_LIGHT_DESCRIPTION,
				ctx_note: CTX_NOTE_LIGHT_DESCRIPTION,
				ctx_memory: CTX_MEMORY_LIGHT_DESCRIPTION,
				ctx_search: CTX_SEARCH_LIGHT_DESCRIPTION,
			},
		},
		parameter_descriptions: {
			full: FULL_PARAMETER_DESCRIPTIONS,
			light: LIGHT_PARAMETER_DESCRIPTIONS,
		},
	};
	for (const key of ["descriptions", "parameter_descriptions"] as const) {
		// The plugin uses compaction descriptions; tools-only variants are provider-only.
		const declared =
			key === "descriptions"
				? {
						full: DEFINITION.descriptions.full,
						light: DEFINITION.descriptions.light,
					}
				: DEFINITION[key];
		// ctx_keep is module-only; the shared tools match the plugin, apart from the lists above.
		const shared = Object.fromEntries(
			(["full", "light"] as const).map((surface) => {
				const names = Object.keys(declared[surface]);
				const expected = [
					...Object.keys(plugin[key][surface]),
					"ctx_keep",
				].sort();
				if (jcs(names.sort()) !== jcs(expected)) {
					throw new Error(
						`tool_catalog_v1.json ${key}/${surface} has unexpected tools`,
					);
				}
				return [
					surface,
					Object.fromEntries(
						Object.entries(declared[surface]).filter(
							([name]) => name !== "ctx_keep",
						),
					),
				];
			}),
		);
		const compared = (value: Json): Json =>
			key === "parameter_descriptions"
				? withoutModuleOnlyParameters(value)
				: withoutModuleOnlyDescriptions(value);
		if (
			jcs(compared(shared as unknown as Json)) !==
			jcs(compared(plugin[key] as unknown as Json))
		) {
			throw new Error(`tool_catalog_v1.json ${key} differ from the plugin's`);
		}
	}
	for (const inputs of everyTextInput()) {
		const { memory, dreamer, caveman, language, surface } = inputs;
		const lang = language ?? undefined;
		// The plugin keeps its own time markers (it is frozen at 0.49); the
		// module has none, so it is compared with the plugin's text without them.
		const temporal = false;
		for (const reduce of [true, false]) {
			const variant = reduce ? "primary/reduce" : "primary/no_reduce";
			const expected = buildMagicContextSection(
				null,
				0,
				reduce,
				dreamer,
				temporal,
				caveman,
				false,
				lang,
				memory,
				surface,
			);
			if (withoutStampingTiming(withoutClockNote(renderVariant(variant, inputs))) !== withoutStampingTiming(expected)) {
				throw new Error(
					`${variant} differs from the plugin for ${JSON.stringify(inputs)}`,
				);
			}
			const overridden = buildMagicContextSection(
				null,
				0,
				reduce,
				dreamer,
				temporal,
				caveman,
				false,
				lang,
				memory,
				surface,
				OVERRIDE_SAMPLE,
			);
			if (
				withoutOverrideMarkings(
					renderVariant(variant, inputs, OVERRIDE_SAMPLE),
					inputs,
				) !== overridden
			) {
				throw new Error(
					`the override text differs from the plugin for ${JSON.stringify(inputs)}`,
				);
			}
		}
		const subagent = buildMagicContextSection(
			null,
			0,
			true,
			dreamer,
			temporal,
			caveman,
			true,
			lang,
			memory,
			surface,
		);
		// The module's subagent reminder also names its module-only keep tool.
		const keepReminder =
			surface === "full"
				? " or to name what to keep with `ctx_keep`"
				: " and `ctx_keep`";
		const moduleSubagent = renderVariant("subagent", inputs);
		if (
			moduleSubagent.split(keepReminder).length !== 2 ||
			withoutStampingTiming(moduleSubagent.replace(keepReminder, "")) !== withoutStampingTiming(subagent)
		) {
			throw new Error(
				`subagent differs from the plugin for ${JSON.stringify(inputs)}`,
			);
		}
	}
}

/**
 * The 0.50 stamping guidance the module ships ahead of the 0.49 plugin: both
 * wordings normalize to one placeholder so the parity check still catches any
 * other drift while the plugin stays on the old text until its next patch.
 */
function withoutStampingTiming(text: string): string {
	return text
		.replace(
			"Stamp at most once per turn, at the end: add one `ctx_reduce` to the last batch of tool calls your turn makes, naming every large item you no longer need for the work ahead. A stamp takes effect only at the next sweep, so stamping on every step costs output and saves nothing. Never call it on its own after your final answer: a turn that ends in a tool call takes one more model request, which reads the whole prompt again. When Magic Context's reminder arrives in the middle of a turn, stamp in your next batch instead.",
			"[STAMP]",
		)
		.replace(
			"Stamp at most once per turn, at the end: add one `ctx_reduce` to your turn's last batch, naming every large item you no longer need; a stamp takes effect only at the next sweep, so stamping on every step costs output and saves nothing; never stamp on its own after your final answer, which costs one more full-prompt request; when the reminder arrives mid-turn, stamp in your next batch instead;",
			"[STAMP]",
		)
		.replace(
			"Stamp only when it costs nothing extra. Put `ctx_reduce` in the same batch as a call you are making anyway, and name in it every item that no longer needs to stay. Never send a reply that only stamps, and leave small items alone, such as short confirmations or `ctx_reduce` results.",
			"[STAMP]",
		)
		.replace(
			"Stamp only in the same batch as a call you are making anyway, never in a reply of its own, and leave small items alone, such as short confirmations or `ctx_reduce` results.",
			"[STAMP]",
		)
		.replace(
			"Stamp only alongside a call you are making anyway, never in a reply of its own, and leave small items;",
			"[STAMP]",
		)
		.replace(
			" An output is used once you've taken what you need from it into your reasoning or your answer.",
			"",
		)
		.replace(
			" When Magic Context's reminder says unstamped material is piling up, stamp what you can in your next batch.",
			"",
		);
}

/** A stand-in for a user's guidance override, for the parity check and the matrix. */
const OVERRIDE_SAMPLE =
	"## My guidance\n\nA user's own section, with {{braces}} kept as typed.";

/**
 * `text` with `part` taken out, failing unless it holds `part` exactly once.
 * The module's guidance differs from the plugin's only by such parts.
 */
function withoutOnce(text: string, part: string, what: string): string {
	const pieces = text.split(part);
	if (pieces.length !== 2) {
		throw new Error(`the module's text should hold ${what} exactly once`);
	}
	return pieces.join("");
}

/**
 * A head's guidance names the clock note in its list of records (the
 * markings Magic Context puts in the context), a note only the module
 * sends; the plugin's text has no such item.
 */
function withoutClockNote(text: string): string {
	const record = DEFINITION.texts.clock_note_record;
	if (record === undefined) throw new Error("no clock_note_record text");
	return withoutOnce(text, record, "the clock-note record");
}

/**
 * A user's override is followed by the paragraph listing Magic Context's markings, which the
 * plugin adds only with its time markers on.
 */
function withoutOverrideMarkings(text: string, inputs: TextInputs): string {
	const directive = buildPrimaryLanguageDirective(inputs.language ?? undefined);
	const markings = renderText(
		"override_markings",
		{
			memory: inputs.memory,
			dreamer: inputs.dreamer,
			caveman: inputs.caveman,
			language: directive !== "",
		},
		{ language_directive: directive },
	);
	return withoutOnce(text, markings, "the markings paragraph");
}

/** Languages the parity check and the matrix cover: none, and one with a directive. */
const SAMPLE_LANGUAGES: (string | null)[] = [null, "fr"];

function* everyTextInput(): Generator<TextInputs> {
	for (const surface of ["full", "light"] as Surface[]) {
		for (const language of SAMPLE_LANGUAGES) {
			for (let bits = 0; bits < 8; bits++) {
				yield {
					memory: (bits & 1) !== 0,
					dreamer: (bits & 2) !== 0,
					caveman: (bits & 4) !== 0,
					language,
					surface,
				};
			}
		}
	}
}

/**
 * The digest of every guidance text for every input combination, for the Rust
 * module's renderer to reproduce. Written to the module's testdata.
 */
function guidanceMatrix(): JsonObject {
	const cases: JsonObject[] = [];
	for (const inputs of everyTextInput()) {
		const entries: [string, string | undefined][] = [
			["primary/reduce", undefined],
			["primary/no_reduce", undefined],
			["subagent", undefined],
			["tools_only", undefined],
			["primary/reduce", OVERRIDE_SAMPLE],
			["head/reduce", undefined],
			["head/no_reduce", undefined],
			["worker", undefined],
		];
		for (const [variant, override] of entries) {
			const text = renderVariant(variant as "primary/reduce", inputs, override);
			cases.push({
				variant,
				override: override !== undefined,
				...inputs,
				bytes: Buffer.byteLength(text, "utf8"),
				sha256: sha256Hex(text),
			} as unknown as JsonObject);
		}
	}
	return { override_sample: OVERRIDE_SAMPLE, cases } as JsonObject;
}

/** The user and project configuration every example resolves against. */
interface ResolvedConfig {
	compaction_enabled: boolean;
	memory_enabled: boolean;
	dreamer_runnable: boolean;
	caveman_text_compression: boolean;
	language: string | null;
	prompt_surface: { default: Surface; models: Record<string, Surface> };
	guidance_override_sha256: string | null;
	tool_descriptions: Record<string, string>;
	disabled_tools: string[];
}

export const EXAMPLE_CONFIG: ResolvedConfig = {
	compaction_enabled: true,
	memory_enabled: true,
	dreamer_runnable: true,
	caveman_text_compression: false,
	language: null,
	prompt_surface: {
		default: "full",
		models: { "anthropic/claude-haiku-4-5": "light" },
	},
	guidance_override_sha256: null,
	tool_descriptions: {},
	disabled_tools: [],
};

// ── Canonical JSON and digests ────────────────────────────────────────────

/**
 * RFC 8785 (JCS) for the values these payloads hold: objects, arrays, strings,
 * booleans, null and safe integers. Key order is UTF-16 code-unit order, which
 * is what Array.prototype.sort gives for strings; strings and integers are
 * written exactly as JSON.stringify writes them, which is what RFC 8785 requires.
 */
export function jcs(value: Json): string {
	if (
		value === null ||
		typeof value === "boolean" ||
		typeof value === "string"
	) {
		return JSON.stringify(value);
	}
	if (typeof value === "number") {
		if (!Number.isSafeInteger(value)) {
			throw new Error(`generate.ts writes only safe integers, got ${value}`);
		}
		return JSON.stringify(value);
	}
	if (Array.isArray(value)) {
		return `[${value.map(jcs).join(",")}]`;
	}
	const keys = Object.keys(value).sort();
	return `{${keys.map((key) => `${JSON.stringify(key)}:${jcs(value[key] as Json)}`).join(",")}}`;
}

export function sha256Hex(text: string): string {
	return createHash("sha256").update(text, "utf8").digest("hex");
}

const SUBSCHEMA_KEYWORDS = new Set([
	"items",
	"additionalItems",
	"additionalProperties",
	"unevaluatedItems",
	"unevaluatedProperties",
	"not",
	"if",
	"then",
	"else",
	"contains",
	"propertyNames",
]);
const SUBSCHEMA_ARRAY_KEYWORDS = new Set([
	"prefixItems",
	"anyOf",
	"oneOf",
	"allOf",
]);
const SUBSCHEMA_MAP_KEYWORDS = new Set([
	"properties",
	"patternProperties",
	"dependentSchemas",
	"$defs",
	"definitions",
]);

/** The tool-provider/v1 structural schema: `description` removed from every schema object. */
export function structuralSchema(schema: Json): Json {
	if (schema === null || typeof schema !== "object" || Array.isArray(schema))
		return schema;
	const out: JsonObject = {};
	for (const [key, value] of Object.entries(schema)) {
		if (key === "description") continue;
		if (SUBSCHEMA_KEYWORDS.has(key)) {
			out[key] = structuralSchema(value);
		} else if (SUBSCHEMA_ARRAY_KEYWORDS.has(key) && Array.isArray(value)) {
			out[key] = value.map(structuralSchema);
		} else if (
			SUBSCHEMA_MAP_KEYWORDS.has(key) &&
			value !== null &&
			typeof value === "object" &&
			!Array.isArray(value)
		) {
			out[key] = Object.fromEntries(
				Object.entries(value).map(([name, sub]) => [
					name,
					structuralSchema(sub),
				]),
			);
		} else {
			out[key] = value;
		}
	}
	return out;
}

export function schemaDigest(schema: Json): string {
	return sha256Hex(jcs(structuralSchema(schema)));
}

// ── Resolution ───────────────────────────────────────────────────────────

interface CatalogRequest {
	preset?: string;
	params: JsonObject;
	composition?: JsonObject;
	system_text?: { preset: string; params: JsonObject };
	digest_only?: boolean;
}

/**
 * The surface from Magic Context's own config: the request's optional `model`
 * param (the starter fixes it when it builds the session's plan, so a later
 * model switch changes nothing until the next refresh) looked up in
 * `prompt_surface.models` through the plugin's model-key walk, then
 * `prompt_surface.default`.
 */
function resolvedSurface(params: JsonObject, config: ResolvedConfig): Surface {
	const model = typeof params.model === "string" ? params.model : undefined;
	return resolvePromptSurface(config.prompt_surface, model).preset;
}

/** Resolve aliases from the asset table shared by this generator and the Rust catalog. */
export function parsePreset(name: string): Preset {
	const preset = Object.hasOwn(DEFINITION.preset_aliases, name)
		? DEFINITION.preset_aliases[name]
		: name;
	if (!(PRESETS as readonly string[]).includes(preset)) {
		throw new Error(
			`invalid_request {field: "preset"}: Magic Context defines no preset ${JSON.stringify(name)}`,
		);
	}
	return preset as Preset;
}

/** Missing compaction means Magic Context does not compact this session. */
export function compactsSession(composition?: JsonObject): boolean {
	if (!composition || !Object.hasOwn(composition, "compaction")) return false;
	const item = composition.compaction;
	if (
		item === null ||
		typeof item !== "object" ||
		Array.isArray(item) ||
		typeof item.provider !== "string" ||
		item.provider.length === 0
	) {
		throw new Error('invalid_request {field: "composition.compaction"}');
	}
	return item.provider === MODULE_ID;
}

/** The request's preset, refusing anything Magic Context does not define. */
function requestPreset(request: CatalogRequest): Preset {
	const preset = parsePreset(request.preset ?? "head");
	if (
		request.system_text &&
		parsePreset(request.system_text.preset) !== preset
	) {
		throw new Error(
			"the tool item and the text item must name the same preset",
		);
	}
	return preset;
}

function checkParams(
	params: JsonObject,
	allowed: Set<string>,
	field: string,
): void {
	for (const key of Object.keys(params)) {
		if (!allowed.has(key))
			throw new Error(`invalid_request {field: "${field}.${key}"}`);
	}
}

function toolSurface(params: JsonObject, config: ResolvedConfig): Surface {
	if (params.tool_descs === "concise") return "light";
	if (params.tool_descs === "full") return "full";
	return resolvedSurface(params, config);
}

function textSurface(params: JsonObject, config: ResolvedConfig): Surface {
	if (params.surface === "light" || params.surface === "full")
		return params.surface;
	return resolvedSurface(params, config);
}

function inputSchema(tool: ToolId, surface: Surface): JsonObject {
	const descriptions = DEFINITION.parameter_descriptions[surface][tool];
	const structure = toolDefinition(tool).structure;
	const properties = structure.properties as JsonObject;
	const described: JsonObject = {};
	for (const [name, sub] of Object.entries(properties)) {
		const text = descriptions[name];
		if (text === undefined)
			throw new Error(`no ${surface} description for ${tool}.${name}`);
		described[name] = { ...(sub as JsonObject), description: text };
	}
	return { ...structure, properties: described };
}

function servedToolIds(
	request: CatalogRequest,
	config: ResolvedConfig,
): ToolId[] {
	const exclude = new Set(
		(request.params.exclude as string[] | undefined) ?? [],
	);
	for (const name of exclude) {
		if (!(TOOL_ORDER as readonly string[]).includes(name)) {
			throw new Error(`invalid_request {field: "params.exclude"}: ${name}`);
		}
	}
	const scope = (request.params.scope as string | undefined) ?? "all";
	const preset = requestPreset(request);
	const table =
		DEFINITION.preset_tools[
			compactsSession(request.composition) ? "compacting" : "not_compacting"
		];
	return TOOL_ORDER.filter((tool) => {
		if (tool === "ctx_reduce" && !config.compaction_enabled) return false;
		if (!table[preset].includes(tool)) return false;
		if (tool === "ctx_memory" && !config.memory_enabled) return false;
		if (config.disabled_tools.includes(tool)) return false;
		if (exclude.has(tool)) return false;
		if (scope === "read" && !toolDefinition(tool).read_scope) return false;
		return true;
	});
}

function catalogTools(
	request: CatalogRequest,
	config: ResolvedConfig,
): JsonObject[] {
	const surface = toolSurface(request.params, config);
	return servedToolIds(request, config).map((tool) => {
		const schema = inputSchema(tool, surface);
		if (
			tool === "ctx_reduce" &&
			schemaDigest(schema) !== FROZEN_CTX_REDUCE_SCHEMA_DIGEST
		) {
			throw new Error(
				"ctx_reduce's schema is frozen for v1; change it only with the gateway",
			);
		}
		const definition = toolDefinition(tool);
		const description =
			config.tool_descriptions[tool] ??
			(!compactsSession(request.composition)
				? DEFINITION.descriptions.not_compacting[surface][tool]
				: undefined) ??
			(surface === "light"
				? LIGHT_DESCRIPTIONS[tool]
				: FULL_DESCRIPTIONS[tool]);
		return {
			name: tool,
			schema_digest: schemaDigest(schema),
			semantics: definition.semantics,
			result_ops: definition.result_ops,
			capabilities: definition.capabilities,
			description,
			input_schema: schema,
			// The role sends the mark only as `true`; an unmarked tool omits it.
			...(definition.read_only === true ? { read_only: true } : {}),
		};
	});
}

/** The module-only tool's served bytes must come from its shared asset definition. */
function checkKeepMatchesDefinition(): void {
	const definition = toolDefinition("ctx_keep");
	for (const surface of ["full", "light"] as const) {
		const request: CatalogRequest = {
			preset: "worker",
			params: { tool_descs: surface === "full" ? "full" : "concise" },
			composition: { compaction: { provider: MODULE_ID } },
		};
		const keep = catalogTools(request, EXAMPLE_CONFIG).find(
			(tool) => tool.name === "ctx_keep",
		);
		if (
			!keep ||
			keep.description !== DEFINITION.descriptions[surface].ctx_keep ||
			keep.schema_digest !== schemaDigest(definition.structure) ||
			jcs(keep.capabilities) !== jcs(definition.capabilities) ||
			jcs(keep.result_ops) !== jcs(definition.result_ops) ||
			keep.semantics !== definition.semantics
		) {
			throw new Error(`ctx_keep/${surface} differs from its asset definition`);
		}
		const properties = (keep.input_schema as JsonObject)
			.properties as JsonObject;
		for (const [name, description] of Object.entries(
			DEFINITION.parameter_descriptions[surface].ctx_keep,
		)) {
			if ((properties[name] as JsonObject)?.description !== description) {
				throw new Error(
					`ctx_keep/${surface} parameter ${name} differs from its asset definition`,
				);
			}
		}
	}
}

/**
 * Magic Context's own tool names as the request's composition lists them. A
 * preflight request carries no composition, so the served tool names stand in.
 */
function ownToolNames(request: CatalogRequest, served: ToolId[]): Set<string> {
	const providers = request.composition?.providers as JsonObject[] | undefined;
	if (!providers) return new Set(served);
	const own = providers.find((entry) => entry.provider === MODULE_ID);
	const tools = (own?.tools as JsonObject[] | undefined) ?? [];
	return new Set(tools.map((tool) => tool.name as string));
}

/**
 * The text for the request's system_text item. The examples' config has no
 * guidance override; the module renders a user's override through the
 * definition's `override` text, which the parity check and the matrix cover.
 */
function guidanceText(request: CatalogRequest, config: ResolvedConfig): string {
	const item = request.system_text;
	if (!item) throw new Error("guidanceText needs a system_text item");
	const own = ownToolNames(request, servedToolIds(request, config));
	const preset = requestPreset(request);
	const compacting = compactsSession(request.composition);
	if (!compacting && preset !== "head") return "";
	const requiredTools = !compacting
		? ["ctx_search", "ctx_note"]
		: preset === "head"
			? ["ctx_expand", "ctx_search", "ctx_note"]
			: ["ctx_expand", "ctx_search"];
	for (const required of requiredTools) {
		if (!own.has(required)) {
			throw new Error(
				`no shipped text names the session without ${required} (open question 3)`,
			);
		}
	}
	const reduce = own.has("ctx_reduce");
	const inputs: TextInputs = {
		memory: config.memory_enabled && own.has("ctx_memory"),
		dreamer: config.dreamer_runnable,
		caveman: config.caveman_text_compression,
		language: config.language,
		surface: textSurface(item.params, config),
	};
	if (preset !== "head") {
		// A subagent without ctx_reduce has no tagged messages and no archive use,
		// so it gets no guidance (the OpenCode plugin behaves the same way).
		if (!reduce) return "";
		return renderVariant("worker", inputs);
	}
	return renderVariant(
		!compacting ? "tools_only" : reduce ? "head/reduce" : "head/no_reduce",
		inputs,
	);
}

/**
 * A hash over every model-facing string this build ships, so a wording change
 * moves the digest: every guidance template and fragment in the definition
 * (the tools-only texts included), every tool description and every parameter
 * description. `checkTextRevisionCoversAssets` fails the run when a shipped
 * guidance asset is not covered by it.
 */
function textRevision(): string {
	return sha256Hex(
		jcs({
			texts: DEFINITION.texts,
			descriptions: DEFINITION.descriptions,
			parameters: DEFINITION.parameter_descriptions,
			language_names: DEFINITION.language_names,
		} as unknown as JsonObject),
	);
}

/**
 * The Rust module's guidance.get assets, and the definition text each is
 * rendered from at the example config. They are still served by guidance.get,
 * so they must stay renderings of texts `text_revision` covers.
 */
const LEGACY_GUIDANCE_ASSETS: Record<string, string> = {
	"guidance_primary.txt": "primary/reduce/full",
	"guidance_light_primary.txt": "primary/reduce/light",
	"guidance_no_reduce.txt": "primary/no_reduce/full",
	"guidance_light_no_reduce.txt": "primary/no_reduce/light",
};

/** The definition's own files, every byte of which `text_revision` covers. */
const DEFINITION_ASSETS = [
	"tool_catalog_v1.json",
	"catalog_tools_only.txt",
	"catalog_tools_only_light.txt",
];

/**
 * Assets no catalog or guidance answer serves, so no model sees their bytes:
 * the settings schema ck-mc declares to the daemon (`managed-settings`).
 */
const NON_CATALOG_ASSETS = ["settings-schema.json"];

/**
 * Fail when the module ships a guidance asset `text_revision` does not cover:
 * every file in the assets directory is part of the definition, a
 * guidance.get asset equal to a definition text rendered at the example
 * config, or one of the assets no answer serves.
 */
function checkTextRevisionCoversAssets(): void {
	for (const file of readdirSync(ASSETS)) {
		if (DEFINITION_ASSETS.includes(file) || NON_CATALOG_ASSETS.includes(file)) continue;
		const text = LEGACY_GUIDANCE_ASSETS[file];
		if (text === undefined) {
			throw new Error(
				`assets/${file} is not covered by text_revision; add it to the definition`,
			);
		}
		const flags: TextFlags = {
			memory: EXAMPLE_CONFIG.memory_enabled,
			dreamer: EXAMPLE_CONFIG.dreamer_runnable,
			caveman: EXAMPLE_CONFIG.caveman_text_compression,
			language: false,
		};
		const rendered = renderText(text, flags, { language_directive: "" });
		if (readFileSync(join(ASSETS, file), "utf8") !== rendered) {
			throw new Error(
				`assets/${file} is not the rendering of the definition's ${text}`,
			);
		}
	}
	for (const file of DEFINITION_ASSETS) {
		if (!existsSync(join(ASSETS, file)))
			throw new Error(`assets/${file} is missing`);
	}
}

function preflightDigest(
	item: { preset: string; params: JsonObject },
	config: ResolvedConfig,
): string {
	return sha256Hex(
		jcs({
			format: "magic-context/preflight/1",
			preset: item.preset,
			params: item.params,
			config: config as unknown as JsonObject,
			text_revision: textRevision(),
		}),
	);
}

/**
 * Refuse an example whose composition lists different Magic Context tools than
 * the request serves: the runner refuses such a fetch, and the text is chosen
 * from the composition, so the example would describe tools it doesn't have.
 */
function checkCompositionMatches(
	request: CatalogRequest,
	served: ToolId[],
): void {
	if (!request.composition) return;
	const listed = [...ownToolNames(request, served)].sort();
	const expected = [...served].sort();
	if (jcs(listed) !== jcs(expected)) {
		throw new Error(
			`composition lists ${listed.join(",")} but the request serves ${expected.join(",")}`,
		);
	}
}

/** Every capability tag in a value, wherever a `capabilities` array holds it. */
function capabilityTags(value: Json, found: string[] = []): string[] {
	if (Array.isArray(value)) {
		for (const item of value) capabilityTags(item, found);
	} else if (value !== null && typeof value === "object") {
		for (const [key, item] of Object.entries(value)) {
			if (key === "capabilities" && Array.isArray(item)) {
				for (const tag of item) if (typeof tag === "string") found.push(tag);
			} else {
				capabilityTags(item, found);
			}
		}
	}
	return found;
}

/** Display entries for exactly the capability tags on the returned tools. */
function capabilityGuides(tools: JsonObject[]): Record<string, JsonObject> {
	const tags = new Set(capabilityTags(tools));
	const entries = DEFINITION.tools.flatMap((tool) =>
		tool.capabilities
			.filter((tag) => tags.has(tag))
			.map((tag): [string, JsonObject] => [
				tag,
				{
					title: tool.capability_guide.title,
					summary: tool.capability_guide.summary,
				},
			]),
	);
	return Object.fromEntries(entries);
}

export function answer(
	request: CatalogRequest,
	config: ResolvedConfig,
): JsonObject {
	checkParams(request.params, TOOL_PARAMS, "params");
	if (request.system_text)
		checkParams(request.system_text.params, TEXT_PARAMS, "system_text.params");
	checkCompositionMatches(request, servedToolIds(request, config));
	const content: JsonObject = {};
	if (request.preset === undefined) content.presets = [...LISTED_PRESETS];
	const compositionDigest = request.composition
		? sha256Hex(jcs(request.composition))
		: undefined;
	if (compositionDigest) content.composition_digest = compositionDigest;
	const tools = catalogTools(request, config);
	const guides = capabilityGuides(tools);
	if (Object.keys(guides).length > 0) content.capability_guides = guides;
	content.tools = tools;
	if (
		compactsSession(request.composition) &&
		requestPreset(request) === "head"
	) {
		content.user_commands = [
			{
				name: "ctx-status",
				description:
					"Show magic context status, pending queue, cache TTL, and debug info",
			},
			{
				name: "ctx-flush",
				description:
					"Force-process all pending magic context operations immediately",
			},
			{
				name: "ctx-wrapup",
				description:
					"Summarize older history while keeping the newest N messages with optional keep-N",
			},
		];
	}
	if (request.system_text) {
		const text = guidanceText(request, config);
		const toolNames = [
			...ownToolNames(request, servedToolIds(request, config)),
		].sort();
		const servedNames = [
			...new Set(
				(content.tools as JsonObject[]).map((tool) => tool.name as string),
			),
		].sort();
		if (jcs(toolNames) !== jcs(servedNames)) {
			throw new Error(
				"system_text.tool_names must equal the sorted, deduplicated served tool names",
			);
		}
		const systemText: JsonObject = {
			text,
			item_digest: sha256Hex(text),
			preflight_digest: preflightDigest(request.system_text, config),
		};
		systemText.tool_names = toolNames;
		if (compositionDigest) systemText.composition_digest = compositionDigest;
		content.system_text = systemText;
	}
	const catalogDigest = sha256Hex(jcs(content));
	if (request.digest_only)
		return { generation: catalogDigest, catalog_digest: catalogDigest };
	return {
		generation: catalogDigest,
		catalog_digest: catalogDigest,
		...content,
	};
}

// ── Example compositions ─────────────────────────────────────────────────

function mcEntry(tools: ToolId[]): JsonObject {
	return {
		provider: MODULE_ID,
		tools: [...tools].sort().map((name) => ({
			name,
			capabilities: toolDefinition(name).capabilities,
		})),
	};
}

/**
 * Part of the AFT file-tools module's catalog for a head session run by Broca,
 * with the capability tags AFT's own catalog fixture declares for those tools.
 */
const AFT_HEAD: JsonObject = {
	provider: "aft",
	tools: [
		{ name: "bash", capabilities: ["shell.exec/v1"] },
		{ name: "bash_status", capabilities: ["shell.exec/v1"] },
		{ name: "edit", capabilities: ["code.edit/v1"] },
		{ name: "outline", capabilities: ["code.outline/v1"] },
		{ name: "read", capabilities: ["code.read/v1"] },
		{ name: "search", capabilities: ["code.search/v1"] },
		{ name: "zoom", capabilities: ["code.outline/v1"] },
	],
};

/**
 * Prefrontal's forwarding tools, tagged in the role's two tiers: the generic
 * unprefixed tag (`browser.use/v1`, `computer.use/v1`), which promises only
 * that a browser or desktop is driven, beside the namespaced tag of the
 * provider whose specific contract the tool follows. Tags are listed in
 * bytewise order, as the compositions' canonical form requires.
 */
const PREFRONTAL_HEAD: JsonObject = {
	provider: "prefrontal-core",
	tools: [
		{
			name: "browser_use",
			capabilities: ["browser.use/v1", "cerebellum:browser.use/v1"],
		},
		{
			name: "computer_use",
			capabilities: ["cerebellum:computer.use/v1", "computer.use/v1"],
		},
	],
};

const ALL_TOOLS: ToolId[] = DEFINITION.preset_tools.compacting.head;
const WITHOUT_REDUCE: ToolId[] = ALL_TOOLS.filter(
	(tool) => tool !== "ctx_reduce",
);
const TOOLS_ONLY = DEFINITION.preset_tools.not_compacting.head;
const HELPER_TOOLS = DEFINITION.preset_tools.compacting.worker;
const MC_COMPACTION: JsonObject = { provider: MODULE_ID };

function helperEntry(): JsonObject {
	const entry = mcEntry(HELPER_TOOLS.filter((tool) => tool !== "ctx_keep"));
	// Keep this example's name-only declaration to cover minimal composition entries.
	(entry.tools as Json[]).push({ name: "ctx_keep" });
	return entry;
}

interface Example {
	name: string;
	request: CatalogRequest;
	/** The Rust module's shipped guidance asset this example's text must equal, if any. */
}

const EXAMPLES: Example[] = [
	{
		name: "presetless",
		request: { params: {} },
	},
	{
		name: "preflight",
		request: { preset: "head", params: {} },
	},
	{
		name: "head-full",
		request: {
			preset: "head",
			params: {},
			composition: {
				providers: [AFT_HEAD, mcEntry(ALL_TOOLS), PREFRONTAL_HEAD],
				compaction: MC_COMPACTION,
			},
			system_text: { preset: "head", params: {} },
		},
	},
	{
		name: "head-full.digest-only",
		request: {
			preset: "head",
			params: {},
			composition: {
				providers: [AFT_HEAD, mcEntry(ALL_TOOLS), PREFRONTAL_HEAD],
				compaction: MC_COMPACTION,
			},
			system_text: { preset: "head", params: {} },
			digest_only: true,
		},
	},
	{
		name: "head-light",
		request: {
			preset: "head",
			params: { tool_descs: "concise" },
			composition: {
				providers: [AFT_HEAD, mcEntry(ALL_TOOLS), PREFRONTAL_HEAD],
				compaction: MC_COMPACTION,
			},
			system_text: { preset: "head", params: { surface: "light" } },
		},
	},
	{
		name: "worker",
		request: {
			preset: "worker",
			params: {},
			composition: {
				providers: [AFT_HEAD, helperEntry()],
				compaction: MC_COMPACTION,
			},
			system_text: { preset: "worker", params: {} },
		},
	},
	{
		name: "no-reduce",
		request: {
			preset: "head",
			params: { exclude: ["ctx_reduce"] },
			composition: {
				providers: [AFT_HEAD, mcEntry(WITHOUT_REDUCE), PREFRONTAL_HEAD],
				compaction: MC_COMPACTION,
			},
			system_text: { preset: "head", params: {} },
		},
	},
	{
		name: "head-no-compaction",
		request: {
			preset: "head",
			params: {},
			composition: {
				providers: [AFT_HEAD, mcEntry(TOOLS_ONLY), PREFRONTAL_HEAD],
			},
			system_text: { preset: "head", params: {} },
		},
	},
	{
		// The surface comes from the frozen `model` param, looked up in the
		// example config's `prompt_surface.models`, not from explicit params.
		name: "head-no-compaction-light",
		request: {
			preset: "head",
			params: { model: "anthropic/claude-haiku-4-5" },
			composition: {
				providers: [AFT_HEAD, mcEntry(TOOLS_ONLY), PREFRONTAL_HEAD],
			},
			system_text: {
				preset: "head",
				params: { model: "anthropic/claude-haiku-4-5" },
			},
		},
	},
	...["worker", "reader"].map(
		(preset): Example => ({
			name: `${preset}-no-compaction`,
			request: {
				preset,
				params: {},
				composition: { providers: [AFT_HEAD] },
				system_text: { preset, params: {} },
			},
		}),
	),
	{
		name: "reader",
		request: {
			preset: "reader",
			params: {},
			composition: {
				providers: [AFT_HEAD, helperEntry()],
				compaction: MC_COMPACTION,
			},
			system_text: { preset: "reader", params: {} },
		},
	},
];

// ── Output ───────────────────────────────────────────────────────────────────────

/** The guidance matrix's path, relative to this directory. */
const MATRIX_PATH = "../../../../testdata/tool-catalog-guidance-matrix.json";

function outputs(): Map<string, string> {
	checkDefinitionMatchesPlugin();
	checkKeepMatchesDefinition();
	checkTextRevisionCoversAssets();
	const files = new Map<string, string>();
	for (const { name, request } of EXAMPLES) {
		const reply = answer(request, EXAMPLE_CONFIG);
		for (const tag of capabilityTags([request as unknown as Json, reply])) {
			const problem = capabilityTagProblem(tag);
			if (problem)
				throw new Error(`${name}: capability tag ${tag}: ${problem}`);
		}
		files.set(`${name}.request.json`, `${JSON.stringify(request, null, 2)}\n`);
		files.set(`${name}.answer.json`, `${JSON.stringify(reply, null, 2)}\n`);
		files.set(`${name}.answer.jcs`, jcs(reply));
	}
	files.set(
		"config.json",
		`${JSON.stringify({ config: EXAMPLE_CONFIG, text_revision: textRevision() }, null, 2)}\n`,
	);
	files.set(MATRIX_PATH, `${JSON.stringify(guidanceMatrix(), null, 2)}\n`);
	return files;
}

// ── Cross-checks against the tool-provider and fetch-plan test vectors ────

/** commons at cortexkit-role-tool-provider 0.4.3, which defines the ten unprefixed tags. */
const COMMONS_REF = "42949fc331d8c318225d8ffa0faa024584237c57";
/**
 * prefrontal at a commit whose fetch-plan vectors (compositions and plans, each
 * as pretty JSON, JCS bytes and SHA-256) pin canonicalization across consumers.
 */
const PREFRONTAL_REF =
	process.env.MC_CATALOG_PREFRONTAL_REF ??
	"c40b81e46e205a30e27a2d0a56d4f91cb5bf0803";

function git(repo: string, args: string[]): string | undefined {
	const run = spawnSync("git", ["-C", repo, ...args], {
		encoding: "utf8",
		maxBuffer: 64 << 20,
	});
	return run.status === 0 ? run.stdout : undefined;
}

/**
 * A sibling repository: the environment variable when set, otherwise the
 * directory next to this repository's main checkout. A worktree's
 * `--git-common-dir` is the main checkout's `.git`, so this also works from one.
 */
function siblingRepo(envName: string, dirName: string): string | undefined {
	const fromEnv = process.env[envName];
	if (fromEnv) return fromEnv;
	const common = git(REPO_ROOT, [
		"rev-parse",
		"--path-format=absolute",
		"--git-common-dir",
	]);
	if (!common) return undefined;
	const candidate = join(dirname(dirname(common.trim())), dirName);
	return existsSync(candidate) ? candidate : undefined;
}

/** True when every number in the value is a safe integer, the only kind this file's JCS writes. */
function integersOnly(value: Json): boolean {
	if (typeof value === "number")
		return Number.isSafeInteger(value) && !Object.is(value, -0);
	if (Array.isArray(value)) return value.every(integersOnly);
	if (value !== null && typeof value === "object")
		return Object.values(value).every(integersOnly);
	return true;
}

interface CrossCheck {
	failures: string[];
	report: string[];
}

/** Validate real plan items, not a guessed role derived from a filename.
 * Empty helper catalogs are valid, but a non-compacting helper plan must omit
 * Magic Context entirely rather than fetching an unnecessary empty item.
 */
export function checkPlanMagicContext(plan: JsonObject): void {
	const compacting = compactsSession(
		plan.composition as JsonObject | undefined,
	);
	for (const key of [
		"tool_items",
		"system_text_items",
		"step_transform_items",
	]) {
		const items = plan[key];
		if (!Array.isArray(items)) continue;
		for (const item of items) {
			if (
				item === null ||
				typeof item !== "object" ||
				Array.isArray(item) ||
				item.provider !== MODULE_ID
			)
				continue;
			const preset = parsePreset(
				typeof item.preset === "string" ? item.preset : "head",
			);
			if (!compacting && preset !== "head") {
				throw new Error(
					`Magic Context ${key} preset ${JSON.stringify(item.preset)} without Magic Context compaction: omit the item`,
				);
			}
		}
	}
}

function crossCheckCommons(repo: string, out: CrossCheck): void {
	const show = (path: string) => git(repo, ["show", `${COMMONS_REF}:${path}`]);
	const compositions = show(
		"test-vectors/tool-provider-v1/composition-digest.json",
	);
	const schemas = show("test-vectors/tool-provider-v1/schema-digest.json");
	const lib = show("crates/cortexkit-role-tool-provider/src/lib.rs");
	if (!compositions || !schemas || !lib) {
		out.report.push(
			`commons: skipped, ${COMMONS_REF.slice(0, 8)} not readable in ${repo}`,
		);
		return;
	}
	let checked = 0;
	let skipped = 0;
	for (const vector of JSON.parse(compositions).digests as JsonObject[]) {
		if (!integersOnly(vector.composition as Json)) {
			skipped++;
			continue;
		}
		checked++;
		const bytes = jcs(vector.composition as Json);
		if (
			bytes !== vector.jcs ||
			sha256Hex(bytes) !== vector.composition_digest
		) {
			out.failures.push(`commons composition-digest: ${vector.name}`);
		}
	}
	const schemaFile = JSON.parse(schemas) as Record<string, JsonObject[]>;
	for (const vector of schemaFile.digests ?? []) {
		if (!integersOnly(vector.schema as Json)) {
			skipped++;
			continue;
		}
		checked++;
		if (schemaDigest(vector.schema as Json) !== vector.schema_digest) {
			out.failures.push(`commons schema-digest: ${vector.name}`);
		}
	}
	for (const [kind, same] of [
		["same_digest", true],
		["different_digest", false],
	] as const) {
		for (const pair of schemaFile[kind] ?? []) {
			if (!integersOnly(pair.a as Json) || !integersOnly(pair.b as Json)) {
				skipped++;
				continue;
			}
			checked++;
			const equal =
				schemaDigest(pair.a as Json) === schemaDigest(pair.b as Json);
			if (equal !== same)
				out.failures.push(`commons schema-digest ${kind}: ${pair.name}`);
		}
	}
	const block =
		/DEFINED_CAPABILITY_TAGS: &\[&str\] = &\[([\s\S]*?)\];/.exec(lib)?.[1] ??
		"";
	const crateTags = [
		...block.replaceAll(/\/\/.*$/gm, "").matchAll(/"([^"]+)"/g),
	].map((m) => m[1]);
	if (jcs(crateTags) !== jcs(DEFINED_CAPABILITY_TAGS)) {
		out.failures.push(
			`commons DEFINED_CAPABILITY_TAGS is ${crateTags.join(", ")}`,
		);
	}
	out.report.push(
		`commons ${COMMONS_REF.slice(0, 8)}: ${checked} digest vectors match (${skipped} with floats skipped); defined tags match`,
	);
}

function checkPrefrontalMagicContextTags(
	value: Json,
	vectorFile: string,
	out: CrossCheck,
): void {
	const object = value as JsonObject;
	const composition = (object.composition ?? value) as JsonObject;
	const providers = composition?.providers;
	if (!Array.isArray(providers)) return;
	for (const provider of providers) {
		if (
			provider === null ||
			typeof provider !== "object" ||
			Array.isArray(provider) ||
			provider.provider !== MODULE_ID ||
			!Array.isArray(provider.tools)
		)
			continue;
		for (const entry of provider.tools) {
			if (
				entry === null ||
				typeof entry !== "object" ||
				Array.isArray(entry) ||
				typeof entry.name !== "string" ||
				!Array.isArray(entry.capabilities)
			)
				continue;
			const definition = TOOL_DEFINITIONS.get(entry.name);
			const expected = definition?.capabilities ?? [];
			const actual = entry.capabilities;
			if (jcs(expected) !== jcs(actual)) {
				out.failures.push(
					`prefrontal ${vectorFile} tool ${entry.name}: expected tags ${JSON.stringify(expected)}, actual tags ${JSON.stringify(actual)}`,
				);
			}
		}
	}
}

function crossCheckPrefrontal(repo: string, out: CrossCheck): void {
	const dir = "test-vectors/fetch-plan-v1";
	const listing = git(repo, ["show", `${PREFRONTAL_REF}:${dir}`]);
	if (!listing) {
		out.report.push(
			`prefrontal: skipped, ${PREFRONTAL_REF.slice(0, 8)} not readable in ${repo}`,
		);
		return;
	}
	let checked = 0;
	let skipped = 0;
	// Read both tree entries and vector bytes via git show; the sibling's
	// working tree is neither a source nor a destination for this check.
	function vectorPaths(tree: string, path: string): string[] {
		return tree.split("\n").flatMap((entry) => {
			if (entry.endsWith(".jcs")) return [`${path}/${entry}`];
			if (!entry.endsWith("/")) return [];
			const child = `${path}/${entry.slice(0, -1)}`;
			const contents = git(repo, ["show", `${PREFRONTAL_REF}:${child}`]);
			if (contents === undefined) {
				out.failures.push(`prefrontal: unreadable tree ${child}`);
				return [];
			}
			return vectorPaths(contents, child);
		});
	}
	for (const path of vectorPaths(listing, dir)) {
		const stem = path.slice(0, -".jcs".length);
		const show = (suffix: string) =>
			git(repo, ["show", `${PREFRONTAL_REF}:${stem}${suffix}`]);
		const pretty = show(".json");
		const bytes = show(".jcs");
		const digest = show(".sha256");
		if (pretty === undefined || bytes === undefined || digest === undefined) {
			out.failures.push(`prefrontal: incomplete vector ${stem}`);
			continue;
		}
		const value = JSON.parse(pretty) as Json;
		if (!integersOnly(value)) {
			skipped++;
			continue;
		}
		checked++;
		const name = stem.slice(dir.length + 1);
		const previousFailures = out.failures.length;
		checkPrefrontalMagicContextTags(value, name, out);
		if (name.startsWith("plans/")) {
			try {
				checkPlanMagicContext(value as JsonObject);
			} catch (error) {
				out.failures.push(
					`prefrontal ${name}: ${error instanceof Error ? error.message : error}`,
				);
			}
		}
		if (jcs(value) !== bytes || sha256Hex(bytes) !== digest.trim()) {
			out.failures.push(`prefrontal ${stem.slice(dir.length + 1)}`);
		}
		if (stem === `${dir}/plans/broca-head-no-compaction`) {
			const plan = value as JsonObject;
			const computed = sha256Hex(jcs(plan.composition));
			if (computed !== plan.composition_digest) {
				out.failures.push(
					`prefrontal plans/broca-head-no-compaction composition_digest: computed ${computed}, declared ${plan.composition_digest}`,
				);
			}
			out.report.push(
				`prefrontal plans/broca-head-no-compaction composition_digest: ${computed}`,
			);
		}
		out.report.push(
			`prefrontal ${name}: ${out.failures.length === previousFailures ? "PASS" : "FAIL"}`,
		);
	}
	if (checked === 0)
		out.failures.push("prefrontal: no fetch-plan vectors found");
	out.report.push(
		`prefrontal ${PREFRONTAL_REF.slice(0, 8)}: ${checked} fetch-plan vectors checked (${skipped} with floats skipped)`,
	);
}

function crossCheck(): CrossCheck {
	const out: CrossCheck = { failures: [], report: [] };
	const commons = siblingRepo("MC_CATALOG_COMMONS_REPO", "commons");
	if (commons) crossCheckCommons(commons, out);
	else out.report.push("commons: skipped, repository not found");
	const prefrontal = siblingRepo("MC_CATALOG_PREFRONTAL_REPO", "prefrontal");
	if (prefrontal) crossCheckPrefrontal(prefrontal, out);
	else out.report.push("prefrontal: skipped, repository not found");
	return out;
}

function main(): void {
	const here = join(
		REPO_ROOT,
		"crates/mc-module/src/catalog/fixtures/tool-catalog",
	);
	const check = process.argv.includes("--check");
	const crossChecks = process.argv.includes("--examples-only")
		? { failures: [], report: ["external vectors skipped (--examples-only)"] }
		: crossCheck();
	for (const line of crossChecks.report) console.log(`cross-check ${line}`);
	if (crossChecks.failures.length > 0) {
		console.error(`cross-check failed: ${crossChecks.failures.join("; ")}`);
		process.exit(1);
	}
	const differing: string[] = [];
	const generated = outputs();
	for (const [relative, content] of generated) {
		const path = join(here, relative);
		if (check) {
			let current: string | undefined;
			try {
				current = readFileSync(path, "utf8");
			} catch {
				current = undefined;
			}
			if (current !== content) differing.push(relative);
		} else {
			mkdirSync(dirname(path), { recursive: true });
			writeFileSync(path, content);
		}
	}
	if (check && differing.length > 0) {
		console.error(`out of date: ${differing.join(", ")}`);
		process.exit(1);
	}
	console.log(
		`${check ? "all example files are current" : "wrote example files"}: ${EXAMPLES.length} examples, ${generated.size} files, ${(guidanceMatrix().cases as Json[]).length} guidance cases`,
	);
}

if (import.meta.main) main();
