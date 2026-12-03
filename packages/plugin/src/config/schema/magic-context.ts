import { homedir } from "node:os";
import { z } from "zod";
import { isValidLanguageCode } from "../../agents/language-directive";
import { isValidCron } from "../../features/magic-context/dreamer/cron";
import type {
    AGENTIC_DREAM_TASKS,
    DreamTaskName,
} from "../../features/magic-context/dreamer/task-registry";
import { toolTemplateError } from "../../shared/historian-tool-template";
import { isValidPromptSurfaceModelKey } from "../../shared/prompt-surface";
import { DEFAULT_PROTECTED_TOOLS, mergeProtectedTools } from "../../shared/protected-tools-policy";
import { AgentOverrideConfigSchema } from "./agent-overrides";

export const DEFAULT_EXECUTE_THRESHOLD_PERCENTAGE = 65;
// Output reservation now removes generation capacity from the usable window.
// The 90% cap leaves roughly 10% of that safe input budget for mid-turn growth;
// escalation derives above the effective threshold and the 95% wall stays fixed.
export const EXECUTE_THRESHOLD_CAP_MESSAGE =
    "execute_threshold is capped at 90% for cache safety: output capacity is reserved from the usable context window, and the remaining 10% absorbs mid-turn growth before the absolute 95% emergency wall. Use a value between 20 and 90.";
export const DEFAULT_HISTORIAN_TIMEOUT_MS = 600_000;
export const DEFAULT_HISTORY_BUDGET_PERCENTAGE = 0.15;

// Minimum absolute token floor for protected_tokens. Kept as a named constant so
// the schema's `.min()` and the loader's below-minimum warning share ONE source
// of truth — the loader must not duplicate the literal 4000.
export const PROTECTED_TOKENS_MIN = 4000;

export const DEFAULT_LOCAL_EMBEDDING_MODEL = "Xenova/all-MiniLM-L6-v2";

// Re-exported from the (DB-free) task registry so the schema and the runtime
// scheduler share ONE source of truth for task names. DreamingTask remains the
// agentic tasks (those driven by buildDreamTaskPrompt); CANONICAL_DREAM_TASKS
// is the full task set used for per-task scheduling config.
export type DreamingTask = (typeof AGENTIC_DREAM_TASKS)[number];

/** Valid thinking levels for Pi subagents. Maps to Pi's --thinking CLI flag.
 *  Off: disable reasoning. Minimal/low/medium/high/xhigh/max: increasing reasoning depth.
 *  `max` was added in Pi 0.83.0.
 *  Pi-only — OpenCode uses `variant` in agent config instead. */
export const PiThinkingLevelSchema = z
    .enum(["off", "minimal", "low", "medium", "high", "xhigh", "max"])
    .optional();
export type PiThinkingLevel = z.infer<typeof PiThinkingLevelSchema>;

/** OMP accepts Pi's thinking levels plus host-managed inheritance and automatic selection. */
export const OmpThinkingLevelSchema = z
    .enum(["off", "minimal", "low", "medium", "high", "xhigh", "max", "inherit", "auto"])
    .optional();
export type OmpThinkingLevel = z.infer<typeof OmpThinkingLevelSchema>;

/** Pi-only child-process controls. This block is intentionally optional so an
 * absent allowlist preserves Pi's normal extension discovery behavior. */
export const PiConfigSchema = z
    .object({
        subagent_extensions: z
            .array(z.string().trim().min(1))
            .optional()
            .describe(
                "User-only allowlist of Pi extensions for Magic Context subagent children. When set, children use --no-extensions and load only these entries (plus Magic Context's scoped child extension where applicable). Relative paths resolve from ~/.pi/agent, matching Pi's settings.json package location. Unset preserves normal Pi extension discovery.",
            ),
    })
    .optional();
export type PiConfig = NonNullable<z.infer<typeof PiConfigSchema>>;

/**
 * Route the built-in prompt surface without changing guidance or tool registration.
 * Project config can choose preset routing; only user config can provide override text.
 */
export const PromptSurfacePresetSchema = z.enum(["full", "light"]);
export type { PromptSurfacePreset } from "../../shared/prompt-surface";

const PromptSurfaceModelKeySchema = z.string().refine(isValidPromptSurfaceModelKey, {
    message:
        "Use a non-empty bare model key, provider/model key, or the literal provider/* wildcard; model IDs may contain additional slashes and matching is case-sensitive.",
});
// Tool-description keys must be non-empty IDs; harness-specific known-tool
// validation can run when a user override is applied.
const PromptSurfaceToolKeySchema = z.string().refine((value) => value.trim().length > 0, {
    message: "tool description keys must not be empty or whitespace-only",
});

export const PromptSurfaceConfigSchema = z
    .object({
        default: PromptSurfacePresetSchema.default("full").describe(
            'Fallback prompt-surface preset ("full" or "light").',
        ),
        models: z
            .record(PromptSurfaceModelKeySchema, PromptSurfacePresetSchema)
            .optional()
            .describe(
                "Literal per-model routing. Keys are bare model IDs, provider/model, or provider/*; matching is case-sensitive and preserves additional slashes in model IDs.",
            ),
        guidance_override_path: z
            .string()
            .refine((value) => value.trim().length > 0, {
                message: "guidance_override_path must not be empty or whitespace-only",
            })
            .optional()
            .describe(
                "USER-LEVEL ONLY path to a complete primary guidance section. Relative paths resolve from the user config file.",
            ),
        tool_descriptions: z
            .record(
                PromptSurfaceToolKeySchema,
                z.string().refine((value) => value.trim().length > 0, {
                    message: "tool description values must not be empty or whitespace-only",
                }),
            )
            .optional()
            .describe(
                "USER-LEVEL ONLY top-level description overrides keyed by ctx_* tool ID; parameter schemas and descriptions are unchanged.",
            ),
    })
    .describe(
        "Prompt-surface preset routing. Project config may select default/models, while guidance_override_path and tool_descriptions are user-level only.",
    );
export type PromptSurfaceConfig = z.infer<typeof PromptSurfaceConfigSchema>;

/**
 * The flat model-resolution fields are the only fields that move into harness
 * blocks. Keeping this inventory next to the schema gives the loader migration
 * an exhaustive contract instead of a catch-all rule.
 */
export const PER_HARNESS_MIGRATION_INVENTORY = {
    historian: {
        retained: [
            "temperature",
            "top_p",
            "prompt",
            "tools",
            "disable",
            "description",
            "mode",
            "color",
            "maxSteps",
            "permission",
            "maxTokens",
            "two_pass",
            "disallowed_tools",
        ],
        migrated_execution: ["model", "fallback_models", "variant", "thinking_level"],
    },
    dreamer: {
        retained: [
            "temperature",
            "top_p",
            "prompt",
            "tools",
            "disable",
            "description",
            "mode",
            "color",
            "maxSteps",
            "permission",
            "maxTokens",
            "inject_docs",
        ],
        migrated_execution: ["model", "fallback_models", "variant", "thinking_level"],
    },
    task: {
        retained: ["schedule", "promotion_threshold", "recency_days"],
        migrated_execution: [
            "model",
            "fallback_models",
            "variant",
            "thinking_level",
            "timeout_minutes",
        ],
    },
} as const;

/** Harness keys that own independent hidden-agent model-selection blocks. */
export const PER_HARNESS_MODEL_KEYS = ["opencode", "pi", "omp"] as const;

/** OpenCode entry objects permit `variant` and reject Pi-only `thinking_level`. */
const OcEntryObjectSchema = z
    .object({
        model: z.string().describe("OpenCode model ID (for example, provider/model)."),
        variant: z.string().optional().describe("OpenCode reasoning variant for this entry."),
    })
    .strict();
export const OcEntrySchema = z.union([z.string(), OcEntryObjectSchema]);
export type OcEntry = z.infer<typeof OcEntrySchema>;

/** Pi entry objects permit `thinking_level` and reject OpenCode-only `variant`. */
const PiEntryObjectSchema = z
    .object({
        model: z.string().describe("Pi model ID (for example, provider/model)."),
        thinking_level: PiThinkingLevelSchema.describe("Pi thinking level for this entry."),
    })
    .strict();
export const PiEntrySchema = z.union([z.string(), PiEntryObjectSchema]);
export type PiEntry = z.infer<typeof PiEntrySchema>;

/** OMP entry objects use Pi's qualifier vocabulary, including OMP-only auto/inherit. */
const OmpEntryObjectSchema = z
    .object({
        model: z.string().describe("OMP model ID (for example, provider/model)."),
        thinking_level: OmpThinkingLevelSchema.describe("OMP thinking level for this entry."),
    })
    .strict();
export const OmpEntrySchema = z.union([z.string(), OmpEntryObjectSchema]);
export type OmpEntry = z.infer<typeof OmpEntrySchema>;

/** Strict model-resolution block used by historian.opencode. */
export const OpenCodeHarnessBlockSchema = z
    .object({
        model: OcEntrySchema.optional().describe(
            "Primary historian OpenCode model entry. When set, only this model and fallback_models are used; exhaustion reports failure, never the session model. When absent, OpenCode inherits the session model.",
        ),
        fallback_models: z
            .array(OcEntrySchema)
            .optional()
            .describe(
                "Ordered historian fallback OpenCode entries. A configured primary never adds the session model after this list. Requires an array; legacy singleton values migrate to a one-element array.",
            ),
        variant: z
            .string()
            .optional()
            .describe(
                "OpenCode reasoning variant for the primary entry when it declares none. Fallback entries declare variants per-entry.",
            ),
    })
    .strict()
    .describe("Strict OpenCode model-resolution block. It accepts no Pi vocabulary.");
export type OpenCodeHarnessBlock = z.infer<typeof OpenCodeHarnessBlockSchema>;

/** Strict model-resolution block used by historian.pi. */
export const PiHarnessBlockSchema = z
    .object({
        model: PiEntrySchema.optional().describe(
            "Primary historian Pi model entry. When set, only this model and fallback_models are used; exhaustion reports failure, never the session model. When absent, Pi does not run the historian.",
        ),
        fallback_models: z
            .array(PiEntrySchema)
            .optional()
            .describe(
                "Ordered historian fallback Pi entries. The session model is never appended. Requires an array; legacy singleton values migrate to a one-element array.",
            ),
        thinking_level: PiThinkingLevelSchema.describe(
            "Pi thinking level for the primary entry when it declares none. Fallback entries declare thinking levels per-entry.",
        ),
    })
    .strict()
    .describe("Strict Pi model-resolution block. It accepts no OpenCode vocabulary.");
export type PiHarnessBlock = z.infer<typeof PiHarnessBlockSchema>;

/** Strict model-resolution block used by historian.omp. */
export const OmpHarnessBlockSchema = z
    .object({
        model: OmpEntrySchema.optional().describe(
            "Primary historian OMP model entry. When set, only this model and fallback_models are used; exhaustion reports failure, never the session model. An absent OMP block inherits the Pi block; a selected block without a model does not run the historian.",
        ),
        fallback_models: z
            .array(OmpEntrySchema)
            .optional()
            .describe(
                "Ordered historian fallback OMP entries. The session model is never appended.",
            ),
        thinking_level: OmpThinkingLevelSchema.describe(
            "OMP thinking level for the primary entry when it declares none. Fallback entries declare thinking levels per-entry.",
        ),
    })
    .strict()
    .describe("Strict OMP model-resolution block. It accepts no OpenCode vocabulary.");
export type OmpHarnessBlock = z.infer<typeof OmpHarnessBlockSchema>;

/** Strict model-resolution block used by historian.broca. */
const BrocaEntryObjectSchema = z
    .object({
        model: z.string().describe("Broca model ID (for example, provider/model)."),
        variant: z.string().optional().describe("Broca reasoning variant for this entry."),
    })
    .strict();
const BrocaEntrySchema = z.union([
    z.string().describe("Broca model ID (for example, provider/model)."),
    BrocaEntryObjectSchema,
]);
export const BrocaHarnessBlockSchema = z
    .object({
        model: BrocaEntrySchema.optional().describe("Primary Broca model entry."),
        fallback_models: z
            .array(BrocaEntrySchema)
            .optional()
            .describe("Ordered fallback Broca entries."),
        variant: z
            .string()
            .optional()
            .describe(
                "Broca reasoning variant for the primary entry when it declares none. Fallback entries declare variants per-entry.",
            ),
    })
    .strict()
    .describe(
        "Strict user-level Broca model-resolution block for ck-mc sessions. Its free-form variant string is forwarded as model.variant in the Broca llm-runner session.send request. When no primary is configured, ck-mc tries the session model after configured fallbacks. TypeScript hosts validate this block but do not resolve models from it.",
    );
export type BrocaHarnessBlock = z.infer<typeof BrocaHarnessBlockSchema>;

/** Strict OpenCode-only execution override for one dreamer task. */
export const OpenCodeTaskExecutionSchema = z
    .object({
        model: OcEntrySchema.optional().describe("OpenCode model entry for this task."),
        fallback_models: z
            .array(OcEntrySchema)
            .optional()
            .describe("Ordered OpenCode fallback entries for this task."),
        variant: z
            .string()
            .optional()
            .describe(
                "OpenCode reasoning variant for this task's primary entry when it declares none. Fallback entries declare variants per-entry.",
            ),
        timeout_minutes: z
            .number()
            .min(5)
            .optional()
            .describe("Minutes allowed for this task before it is aborted."),
    })
    .strict();
export type OpenCodeTaskExecution = z.infer<typeof OpenCodeTaskExecutionSchema>;

/** Strict Pi-only execution override for one dreamer task. */
export const PiTaskExecutionSchema = z
    .object({
        model: PiEntrySchema.optional().describe("Pi model entry for this task."),
        fallback_models: z
            .array(PiEntrySchema)
            .optional()
            .describe("Ordered Pi fallback entries for this task."),
        thinking_level: PiThinkingLevelSchema.describe(
            "Pi thinking level for this task's primary entry when it declares none. Fallback entries declare thinking levels per-entry.",
        ),
        timeout_minutes: z
            .number()
            .min(5)
            .optional()
            .describe("Minutes allowed for this task before it is aborted."),
    })
    .strict();
export type PiTaskExecution = z.infer<typeof PiTaskExecutionSchema>;

/** Strict OMP-only execution override for one dreamer task. */
export const OmpTaskExecutionSchema = z
    .object({
        model: OmpEntrySchema.optional().describe("OMP model entry for this task."),
        fallback_models: z
            .array(OmpEntrySchema)
            .optional()
            .describe("Ordered OMP fallback entries for this task."),
        thinking_level: OmpThinkingLevelSchema.describe(
            "OMP thinking level for this task's primary entry when it declares none. Fallback entries declare thinking levels per-entry.",
        ),
        timeout_minutes: z
            .number()
            .min(5)
            .optional()
            .describe("Minutes allowed for this task before it is aborted."),
    })
    .strict();
export type OmpTaskExecution = z.infer<typeof OmpTaskExecutionSchema>;

/** Strict OpenCode harness block for dreamer execution and task overrides. */
export const DreamerOpenCodeHarnessBlockSchema = z
    .object({
        model: OcEntrySchema.optional().describe("Primary OpenCode model entry."),
        fallback_models: z
            .array(OcEntrySchema)
            .optional()
            .describe(
                "Ordered fallback OpenCode entries. New-shape configuration requires an array; legacy singleton values migrate to a one-element array.",
            ),
        variant: z
            .string()
            .optional()
            .describe(
                "OpenCode reasoning variant for the primary entry when it declares none. Fallback entries declare variants per-entry.",
            ),
        tasks: z
            .record(z.string(), OpenCodeTaskExecutionSchema)
            .optional()
            .describe(
                "OpenCode task execution overrides. Each named task accepts only model, fallback_models, variant, and timeout_minutes.",
            ),
    })
    .strict()
    .describe("Strict OpenCode dreamer model-resolution block. It accepts no Pi vocabulary.");
export type DreamerOpenCodeHarnessBlock = z.infer<typeof DreamerOpenCodeHarnessBlockSchema>;

/** Strict Pi harness block for dreamer execution and task overrides. */
export const DreamerPiHarnessBlockSchema = z
    .object({
        model: PiEntrySchema.optional().describe("Primary Pi model entry."),
        fallback_models: z
            .array(PiEntrySchema)
            .optional()
            .describe(
                "Ordered fallback Pi entries. New-shape configuration requires an array; legacy singleton values migrate to a one-element array.",
            ),
        thinking_level: PiThinkingLevelSchema.describe(
            "Pi thinking level for the primary entry when it declares none. Fallback entries declare thinking levels per-entry.",
        ),
        tasks: z
            .record(z.string(), PiTaskExecutionSchema)
            .optional()
            .describe(
                "Pi task execution overrides. Each named task accepts only model, fallback_models, thinking_level, and timeout_minutes.",
            ),
    })
    .strict()
    .describe("Strict Pi dreamer model-resolution block. It accepts no OpenCode vocabulary.");
export type DreamerPiHarnessBlock = z.infer<typeof DreamerPiHarnessBlockSchema>;

/** Strict OMP harness block for dreamer execution and task overrides. */
export const DreamerOmpHarnessBlockSchema = z
    .object({
        model: OmpEntrySchema.optional().describe("Primary OMP model entry."),
        fallback_models: z
            .array(OmpEntrySchema)
            .optional()
            .describe("Ordered fallback OMP entries."),
        thinking_level: OmpThinkingLevelSchema.describe(
            "OMP thinking level for the primary entry when it declares none. Fallback entries declare thinking levels per-entry.",
        ),
        tasks: z
            .record(z.string(), OmpTaskExecutionSchema)
            .optional()
            .describe(
                "OMP task execution overrides. Each named task accepts only model, fallback_models, thinking_level, and timeout_minutes.",
            ),
    })
    .strict()
    .describe("Strict OMP dreamer model-resolution block. It accepts no OpenCode vocabulary.");
export type DreamerOmpHarnessBlock = z.infer<typeof DreamerOmpHarnessBlockSchema>;

/**
 * A profile may select models but must not alter execution policy. Keep this
 * separate from the full harness schemas, whose dreamer blocks also admit task
 * overrides such as timeout_minutes.
 */
const ProfileOpenCodeModelBlockSchema = z
    .object({
        model: OcEntrySchema.optional().describe("Primary OpenCode model entry."),
        fallback_models: z
            .array(OcEntrySchema)
            .optional()
            .describe("Ordered fallback OpenCode model entries."),
        variant: z
            .string()
            .optional()
            .describe("OpenCode reasoning variant for the primary model entry."),
    })
    .strict()
    .describe("Strict profile-only OpenCode model-selection block.");
const ProfilePiModelBlockSchema = z
    .object({
        model: PiEntrySchema.optional().describe("Primary Pi model entry."),
        fallback_models: z
            .array(PiEntrySchema)
            .optional()
            .describe("Ordered fallback Pi model entries."),
        thinking_level: PiThinkingLevelSchema.describe(
            "Pi thinking level for the primary model entry.",
        ),
    })
    .strict()
    .describe("Strict profile-only Pi model-selection block.");
const ProfileOmpModelBlockSchema = z
    .object({
        model: OmpEntrySchema.optional().describe("Primary OMP model entry."),
        fallback_models: z
            .array(OmpEntrySchema)
            .optional()
            .describe("Ordered fallback OMP model entries."),
        thinking_level: OmpThinkingLevelSchema.describe(
            "OMP thinking level for the primary model entry.",
        ),
    })
    .strict()
    .describe("Strict profile-only OMP model-selection block.");
const ProfileHistorianSchema = z
    .object({
        opencode: ProfileOpenCodeModelBlockSchema.optional(),
        pi: ProfilePiModelBlockSchema.optional(),
        omp: ProfileOmpModelBlockSchema.optional(),
        broca: BrocaHarnessBlockSchema.optional(),
    })
    .strict();
const ProfileDreamerSchema = z
    .object({
        opencode: ProfileOpenCodeModelBlockSchema.optional(),
        pi: ProfilePiModelBlockSchema.optional(),
        omp: ProfileOmpModelBlockSchema.optional(),
    })
    .strict();

export const ConfigProfileSchema = z
    .object({
        historian: ProfileHistorianSchema.optional(),
        dreamer: ProfileDreamerSchema.optional(),
    })
    .strict()
    .describe(
        "User-owned model-selection overlay. Only historian/dreamer harness model blocks are allowed.",
    );
export type ConfigProfile = z.infer<typeof ConfigProfileSchema>;

export const ConfigProfilesSchema = z.record(
    z.string().trim().min(1, "Profile names must not be empty or whitespace-only."),
    ConfigProfileSchema,
);
export type ConfigProfiles = z.infer<typeof ConfigProfilesSchema>;

/** A 5-field cron expression, or "" to disable the task. */
const CronScheduleSchema = z
    .string()
    .refine((s) => s.trim() === "" || isValidCron(s), {
        message:
            'Invalid schedule: use a 5-field cron expression (e.g. "0 3 * * *" for 3am daily, "0 3 * * 0" for Sunday 3am, "0 */6 * * *" every 6h) or "" to disable.',
    })
    .describe('5-field cron schedule (e.g. "0 3 * * *"), or "" to disable this task.');

/**
 * Harness-independent task metadata. These fields stay at dreamer.tasks.<task>
 * during per-harness migration; model execution fields are deliberately absent.
 */
const DreamTaskBaseConfigSchema = z
    .object({
        schedule: CronScheduleSchema.default(""),
        token_budget: z
            .number()
            .int()
            .positive()
            .optional()
            .describe(
                "Cumulative prompt-token investigation budget (input + cache read + cache write) for one tool-loop child. Defaults: 2,500,000 for map-memories and verify; 3,000,000 for verify-broad; other tool-loop tasks vary. Completed answers are retained even if their usage crosses the budget.",
            ),
    })
    .strict();

export const DREAM_TASK_PROMOTION_DEFAULTS = {
    "review-user-memories": 3,
    "promote-primers": 2,
} as const;

const PromotionThresholdSchema = z
    .number()
    .min(2)
    .max(20)
    .default(DREAM_TASK_PROMOTION_DEFAULTS["review-user-memories"])
    .describe(
        "review-user-memories: min candidate observations before promotion is considered (default: 3)",
    );
const PrimerPromotionThresholdSchema = z
    .number()
    .min(2)
    .max(20)
    .default(DREAM_TASK_PROMOTION_DEFAULTS["promote-primers"])
    .describe(
        "promote-primers: min recurring source days before promotion is considered (default: 2)",
    );
export const DreamTaskConfigSchema = DreamTaskBaseConfigSchema.extend({
    promotion_threshold: PromotionThresholdSchema,
});
const ReviewUserMemoriesTaskConfigSchema = DreamTaskBaseConfigSchema.extend({
    promotion_threshold: PromotionThresholdSchema,
});
const PromotePrimersTaskConfigSchema = DreamTaskBaseConfigSchema.extend({
    promotion_threshold: PrimerPromotionThresholdSchema,
});
const RetrospectiveTaskConfigSchema = DreamTaskBaseConfigSchema.extend({
    recency_days: z
        .number()
        .int()
        .min(1)
        .max(3650)
        .default(30)
        .describe("retrospective: collect source messages from only the most recent N days"),
});
export type DreamTaskConfig = z.infer<typeof DreamTaskConfigSchema>;

/** Default schedule per task. Preserves v1 behavior: verify runs nightly;
 *  curate runs weekly; classify runs daily after curation; maintain-docs
 *  defaults OFF (it was not in the v1 default list); the two promoted
 *  post-phases run nightly and are gated. */
const DEFAULT_TASK_SCHEDULES: Record<DreamTaskName, string> = {
    // map-memories is a one-time-style backfill (gate: unmapped memories exist).
    // Default nightly so it drains the pool then no-ops once everything is mapped.
    "map-memories": "0 2 * * *",
    verify: "0 3 * * *",
    "verify-broad": "0 4 * * 0",
    curate: "0 4 * * 0",
    // Daily trickle: chunks are small (~40 memories), so after the initial
    // backfill the per-memory cue compression is cheap to run every night.
    "compress-cues": "0 4 * * *",
    "classify-memories": "0 6 * * *",
    retrospective: "0 5 * * *",
    "maintain-docs": "",
    "evaluate-smart-notes": "0 3 * * *",
    "review-user-memories": "0 3 * * *",
    "promote-primers": "0 3 * * *",
    "refresh-primers": "0 3 * * *",
};

function defaultTaskConfig(task: DreamTaskName): z.input<typeof DreamTaskConfigSchema> {
    const base: z.input<typeof DreamTaskConfigSchema> = { schedule: DEFAULT_TASK_SCHEDULES[task] };
    if (task === "review-user-memories")
        base.promotion_threshold = DREAM_TASK_PROMOTION_DEFAULTS["review-user-memories"];
    if (task === "promote-primers")
        base.promotion_threshold = DREAM_TASK_PROMOTION_DEFAULTS["promote-primers"];
    return base;
}

/** The harness-independent task metadata record. Schedule remains the only
 * disable control; runtime gates are not configuration fields. */
export const DreamTasksSchema = z
    .object({
        "map-memories": DreamTaskBaseConfigSchema.default(() =>
            DreamTaskBaseConfigSchema.parse(defaultTaskConfig("map-memories")),
        ),
        verify: DreamTaskBaseConfigSchema.default(() =>
            DreamTaskBaseConfigSchema.parse(defaultTaskConfig("verify")),
        ),
        "verify-broad": DreamTaskBaseConfigSchema.default(() =>
            DreamTaskBaseConfigSchema.parse(defaultTaskConfig("verify-broad")),
        ),
        curate: DreamTaskBaseConfigSchema.default(() =>
            DreamTaskBaseConfigSchema.parse(defaultTaskConfig("curate")),
        ),
        "compress-cues": DreamTaskBaseConfigSchema.default(() =>
            DreamTaskBaseConfigSchema.parse(defaultTaskConfig("compress-cues")),
        ),
        "classify-memories": DreamTaskBaseConfigSchema.default(() =>
            DreamTaskBaseConfigSchema.parse(defaultTaskConfig("classify-memories")),
        ),
        retrospective: RetrospectiveTaskConfigSchema.default(() =>
            RetrospectiveTaskConfigSchema.parse(defaultTaskConfig("retrospective")),
        ),
        "maintain-docs": DreamTaskBaseConfigSchema.extend({
            max_tokens: z
                .number()
                .int()
                .positive()
                .default(12000)
                .describe(
                    "Maximum combined token count of proposed ARCHITECTURE.md and STRUCTURE.md",
                ),
        }).default(() => ({
            ...DreamTaskBaseConfigSchema.parse(defaultTaskConfig("maintain-docs")),
            max_tokens: 12000,
        })),
        "evaluate-smart-notes": DreamTaskBaseConfigSchema.default(() =>
            DreamTaskBaseConfigSchema.parse(defaultTaskConfig("evaluate-smart-notes")),
        ),
        "review-user-memories": ReviewUserMemoriesTaskConfigSchema.default(() =>
            ReviewUserMemoriesTaskConfigSchema.parse(defaultTaskConfig("review-user-memories")),
        ).describe(
            "Promote recurring user observations into the <user-profile> block. A non-empty schedule also makes the historian collect user observations, but only while the dreamer is runnable (dreamer.disable not true); collection and review follow that one gate and do not depend on memory.enabled.",
        ),
        "promote-primers": PromotePrimersTaskConfigSchema.default(() =>
            PromotePrimersTaskConfigSchema.parse(defaultTaskConfig("promote-primers")),
        ),
        "refresh-primers": DreamTaskBaseConfigSchema.default(() =>
            DreamTaskBaseConfigSchema.parse(defaultTaskConfig("refresh-primers")),
        ),
    })
    .describe(
        "Harness-independent task metadata. schedule, promotion_threshold, and other task metadata remain here; execution settings live under dreamer.opencode.tasks, dreamer.pi.tasks, or dreamer.omp.tasks.",
    );

const AgentMetadataSchema = AgentOverrideConfigSchema.pick({
    temperature: true,
    top_p: true,
    prompt: true,
    tools: true,
    disable: true,
    description: true,
    mode: true,
    color: true,
    maxSteps: true,
    permission: true,
    maxTokens: true,
});

/** Combined dreamer metadata plus independent strict execution blocks. */
export const DreamerConfigSchema = AgentMetadataSchema.omit({
    prompt: true,
    tools: true,
    permission: true,
}).extend({
    // Its own node rather than the one shared with the historian through
    // AgentMetadataSchema: `dreamer.disable` is a live-reload key and the
    // historian's is not, and the live marker is set on the schema node.
    disable: z
        .boolean()
        .optional()
        .describe(
            "Disable the dreamer: no scheduled or manual dream task runs. Also turns off smart notes (ctx_note drops surface_condition even with smart_notes.enabled true) and the historian's collection of user observations for review-user-memories. dreamer.inject_docs still applies.",
        ),
    runner: z
        .enum(["broca", "host"])
        .optional()
        .describe(
            'Only for sessions the ck-mc module serves (through the CortexKit bridge, Broca or the Claude Code gateway): which side runs the dreamer completions the module routes (classify-memories). "host" runs them on the host\'s own carrier, "broca" routes them to the Broca module. When unset, historian.runner applies, and when that is unset too the harness decides the same way it does for the historian. The TypeScript dreamer runs its tasks in this process and does not read this setting. User-level config only.',
        ),
    opencode: DreamerOpenCodeHarnessBlockSchema.optional(),
    pi: DreamerPiHarnessBlockSchema.optional(),
    omp: DreamerOmpHarnessBlockSchema.optional(),
    tasks: DreamTasksSchema.default(() => DreamTasksSchema.parse({})),
    inject_docs: z
        .boolean()
        .default(true)
        .describe(
            "Inject ARCHITECTURE.md and STRUCTURE.md into the m[0] `<project-docs>` block (default true). Not a dreamer setting despite its place under dreamer: it applies on every host, also with dreamer.disable true.",
        ),
});
export type DreamerConfig = z.infer<typeof DreamerConfigSchema>;

/**
 * Historian metadata remains harness-independent. Model resolution moves to strict
 * per-harness blocks; two_pass, turn_two and disallowed_tools stay here. TypeScript hosts do
 * not resolve models from historian.broca, but validate the block for ck-mc sessions.
 */
export const HistorianConfigSchema = AgentMetadataSchema.extend({
    expand_tools: z
        .record(
            z.string(),
            z.union([
                z.string().superRefine((value, ctx) => {
                    const error = toolTemplateError(value);
                    if (error) ctx.addIssue({ code: "custom", message: error });
                }),
                z.literal(false),
            ]),
        )
        .optional()
        .describe(
            'Readable historian tool expansions, keyed by exact host tool name. Templates override built-in defaults; false disables an expansion. Supports ${input.path}, ${output.path}, bare ${output}, array [N], [*].field, .each("${field}"), .join("separator"), .count and final .truncate(N). Missing fields are empty. Historian text and lists have no implicit caps; explicit .truncate(N) keeps complete sentences and marks omitted characters, or emits only the marker if no sentence fits. When the ctx_expand history-recovery tool is called in verbose mode, its tool-call previews retain their original built-in templates and limits (300 characters per placeholder, 10 list elements, 1000 characters per expansion). Valid in user and project config; never changes the wire or default ctx_expand transcript.',
        ),
    opencode: OpenCodeHarnessBlockSchema.optional(),
    pi: PiHarnessBlockSchema.optional(),
    omp: OmpHarnessBlockSchema.optional(),
    broca: BrocaHarnessBlockSchema.optional(),
    runner: z
        .enum(["broca", "host"])
        .optional()
        .describe(
            'Only for sessions the ck-mc module serves (through the CortexKit bridge, Broca or the Claude Code gateway): which side runs the historian completion. "host" queues it for a host process to run on the configured historian model, "broca" routes it to the Broca module. When unset the harness decides: OpenCode 1 and OpenCode 2 use "host", Claude Code (through the Thalamus gateway, which has no host to run a completion) uses "broca". The TypeScript historian runs in this process and does not read this setting. User-level config only — it decides whose provider account pays for the call.',
        ),
    host_runner: z
        .object({
            enabled: z
                .boolean()
                .optional()
                .describe(
                    "Whether this process answers historian runs queued for a claimant (default true). Setting it to false stops the pull loop without changing historian.runner, so an operator can take one machine out of the lane and leave the queued runs for another claimant or for the runner setting to be changed deliberately.",
                ),
        })
        .optional()
        .describe(
            "Controls for this process's historian pull loop, which answers runs the Rust module queues for the host runner (`historian.runner: \"host\"`, or unset on OpenCode 1 and OpenCode 2). User-level config only — it decides whether this machine's provider account is spent on folds.",
        ),
    two_pass: z
        .boolean()
        .default(false)
        .describe(
            "Run a second editor pass over historian output to clean low-signal U: lines and cross-compartment duplicates. Adds ~1 extra API call and ~1.3x cost per historian run. Useful for models without extended thinking support. (default: false)",
        ),
    turn_two: z
        .enum(["on", "off"])
        .default("on")
        .meta({ "x-mc-user-only": true })
        .describe(
            'User-level config only. Verify and reconcile memories in a second historian turn on every model and supported host. "off" disables memory verification. Invalid values are reported and treated as "off". Headless Pi/OMP use one pass because the main host process can exit while the historian\'s second turn is still running in the background. Independent of two_pass, the legacy editor-polish pass, which keeps memory verification dormant while enabled. (default: "on")',
        ),
    disallowed_tools: z
        .array(z.enum(["*", "read", "aft_outline", "aft_zoom", "aft_search"]))
        .default([])
        .describe(
            "Legacy compatibility setting. Historians, recomp and editor passes always run with zero tools and locked permissions; this list no longer changes their tool surface. (default: [])",
        ),
}).optional();
export type HistorianConfig = NonNullable<z.infer<typeof HistorianConfigSchema>>;

const EmbeddingFallbackProviderSchema = z.enum(["local", "openai-compatible", "off"]);

function expandConfigPath(value: string): string {
    const trimmed = value.trim();
    if (trimmed === "~") return homedir();
    if (trimmed.startsWith("~/")) return `${homedir()}/${trimmed.slice(2)}`;
    return trimmed;
}

/**
 * True for an absolute path on POSIX (`/srv/x`) or Windows (`C:\x`, `C:/x`,
 * `\\server\share`). Checked by shape rather than with `node:path`, so a
 * config written for one platform validates the same way on another.
 */
export function isAbsoluteStorePath(value: string): boolean {
    return value.startsWith("/") || /^[A-Za-z]:[\\/]/.test(value) || value.startsWith("\\\\");
}

const DashboardStorePathSchema = z
    .string()
    .trim()
    .min(1)
    .refine((value) => !/\{(env|file):/.test(value), {
        message:
            "dashboard.opencode_db_paths does not expand {env:} or {file:} tokens; write the absolute path",
    })
    .refine(isAbsoluteStorePath, {
        message:
            "dashboard.opencode_db_paths entries must be absolute paths to an opencode.db file or the folder that holds it",
    });

const BaseEmbeddingConfigSchema = z
    .object({
        provider: z
            .enum(["local", "openai-compatible", "off", "synapse"])
            .default("local")
            .describe(
                "Embedding provider. 'local' uses Xenova/all-MiniLM-L6-v2, 'openai-compatible' requires endpoint and model, 'synapse' uses the certified local Synapse lane with an explicit fallback provider, and 'off' disables embeddings. Session history is embedded for semantic ctx_search whenever the provider is not 'off', regardless of memory.enabled; memories are embedded only while memory.enabled is true.",
            ),
        fallback_provider: EmbeddingFallbackProviderSchema.optional().describe(
            "Fallback provider for the Synapse lane. Required when provider is 'synapse'; local, openai-compatible, and off are valid.",
        ),
        model: z
            .string()
            .optional()
            .describe("Embedding model name. Required for openai-compatible, ignored for local."),
        endpoint: z
            .string()
            .optional()
            .describe("API endpoint URL. Required when provider is openai-compatible."),
        api_key: z
            .string()
            .optional()
            .describe(
                "API key for remote embedding provider (optional). In the user config it may be {env:NAME}, {file:path} or {vault:<credential id>}; {vault:} is read only when Magic Context runs as a module (ck-mc) with the CortexKit vault. None of the three expand in a project config.",
            ),
        input_type: z
            .string()
            .optional()
            .describe(
                "Default input_type for stored/indexed (passage) embeddings in the request body. Required by some openai-compatible providers (e.g. NVIDIA NIM). Omitted from the request when unset.",
            ),
        query_input_type: z
            .string()
            .optional()
            .describe(
                "Optional input_type for query (search) embeddings on asymmetric models (e.g. NVIDIA NIM 'query'). When unset, query embeddings use embedding.input_type. Passage/stored content always uses embedding.input_type.",
            ),
        query_instruction: z
            .union([z.string(), z.literal(false)])
            .optional()
            .describe(
                "OpenAI-compatible query prefix override. A string is prepended verbatim to search queries; false disables the built-in model-family instruction. Qwen3-Embedding, gte-Qwen instruct, e5 instruct, and Nomic families have built-in recipes. Query-only changes do not re-embed stored content. User-level only; project values are ignored.",
            ),
        document_prefix: z
            .string()
            .optional()
            .describe(
                "OpenAI-compatible stored-document prefix override, prepended verbatim. Defaults to the model-family recipe (empty for Qwen3/gte/e5 instruct; 'search_document: ' for Nomic). Changing it changes stored vectors and triggers re-embedding. User-level only; project values are ignored.",
            ),
        truncate: z
            .string()
            .optional()
            .describe(
                "Optional truncate mode sent in the embedding request body (e.g. NVIDIA NIM accepts 'NONE' | 'START' | 'END'). Omitted from the request when unset.",
            ),
        dimensions: z
            .number()
            .int()
            .min(1)
            .max(8192)
            .optional()
            .describe(
                "Optional output width for Matryoshka embedding models (e.g. Qwen3-Embedding-8B accepts 768 | 1024 | 2048 | 4096; OpenAI text-embedding-3-* accept smaller widths than native). Sent as the OpenAI-compatible `dimensions` request field. Omitted from the request when unset, so the endpoint default applies. Changing it changes the produced vectors and folds into the embedding model identity, so switching widths re-embeds rather than mixing vector spaces. Not supported for the local provider, and ignored from project config like the other embedding fields (a repository cannot choose how private text is embedded).",
            ),
        max_input_tokens: z
            .number()
            .int()
            .positive()
            .optional()
            .describe(
                "Optional maximum input tokens for chunk embeddings. Defaults conservatively to 512 when omitted.",
            ),
        local_runtime: z
            .enum(["auto", "native", "wasm"])
            .default("auto")
            .describe(
                "Local provider only: ONNX runtime selection. 'auto' uses native under Node and uses WASM under Bun versions before 1.4.0, where Bun's NAPI teardown race can panic on quit; native is restored automatically on Bun 1.4.0+. Inference runs in a dedicated worker after disabling POSIX telemetry in the native process environment. Compiled Bun hosts and hosts without a verified in-process opt-out use a subprocess instead. Windows native ONNX emits OS-controlled ETW diagnostics, not direct uploads. On Bun before 1.4.0, even explicit 'native' uses WASM because native worker teardown can crash the process. Set 'wasm' to avoid loading the native addon on newer hosts too.",
            ),
        local_dtype: z
            .enum([
                "auto",
                "fp32",
                "fp16",
                "q8",
                "int8",
                "uint8",
                "q4",
                "bnb4",
                "q4f16",
                "q2",
                "q2f16",
                "q1",
                "q1f16",
            ])
            .optional()
            .describe(
                "Local provider only: ONNX model dtype passed to the transformers.js feature-extraction pipeline. Accepts the @huggingface/transformers DataType strings (auto, fp32, fp16, q8, int8, uint8, q4, bnb4, q4f16, q2, q2f16, q1, q1f16). Omitted keeps today's behavior (fp32). A non-default value changes the produced vectors and folds into the embedding model identity, so switching dtype re-embeds rather than mixing vector spaces. Useful for selecting a quantized variant (e.g. q8) of a larger multilingual model to cut memory and CPU cost; see issue #259.",
            ),
    })
    .superRefine((data, ctx) => {
        const validationProvider =
            data.provider === "synapse" ? data.fallback_provider : data.provider;
        if (validationProvider === "openai-compatible" && !data.endpoint?.trim()) {
            ctx.addIssue({
                code: "custom",
                path: ["endpoint"],
                message: "endpoint is required when embedding.provider is openai-compatible",
            });
        }

        if (validationProvider === "openai-compatible" && !data.model?.trim()) {
            ctx.addIssue({
                code: "custom",
                path: ["model"],
                message: "model is required when embedding.provider is openai-compatible",
            });
        }
    });

export const EmbeddingConfigSchema = BaseEmbeddingConfigSchema.transform((data) => {
    if (data.provider === "synapse") {
        const model = data.model?.trim();
        const endpoint = data.endpoint?.trim();
        const apiKey = data.api_key?.trim();
        const inputType = data.input_type?.trim();
        const queryInputType = data.query_input_type?.trim();
        const truncate = data.truncate?.trim();
        return {
            provider: "synapse" as const,
            ...(data.fallback_provider ? { fallback_provider: data.fallback_provider } : {}),
            ...(model ? { model } : {}),
            ...(endpoint ? { endpoint } : {}),
            ...(apiKey ? { api_key: apiKey } : {}),
            // dimensions is carried on the synapse block ONLY so it survives to
            // the openai-compatible fallback lane (fallbackConfig rebuilds that
            // provider from this object). Synapse's own lane ignores it — its
            // width is pinned from the first embed response, and a static width
            // here would fight that.
            ...(data.dimensions ? { dimensions: data.dimensions } : {}),
            ...(inputType ? { input_type: inputType } : {}),
            ...(queryInputType ? { query_input_type: queryInputType } : {}),
            ...(data.query_instruction !== undefined
                ? { query_instruction: data.query_instruction }
                : {}),
            ...(data.document_prefix !== undefined
                ? { document_prefix: data.document_prefix }
                : {}),
            ...(truncate ? { truncate } : {}),
            ...(data.max_input_tokens ? { max_input_tokens: data.max_input_tokens } : {}),
        };
    }

    if (data.provider === "local") {
        return {
            provider: "local" as const,
            model: data.model?.trim() || DEFAULT_LOCAL_EMBEDDING_MODEL,
            local_runtime: data.local_runtime,
            ...(data.max_input_tokens ? { max_input_tokens: data.max_input_tokens } : {}),
            // local_dtype is spread CONDITIONALLY: omitting it when unset keeps
            // the identity byte-identical for the common no-dtype config, so
            // adding this field does not force a global re-embed — only configs
            // that actually set a dtype get a new identity (and under per-model
            // coexistence even that just coexists + lazily GCs, never a
            // destructive wipe). Mirrors the truncate fold pattern.
            ...(data.local_dtype ? { local_dtype: data.local_dtype } : {}),
        };
    }

    if (data.provider === "openai-compatible") {
        const apiKey = data.api_key?.trim();
        const inputType = data.input_type?.trim();
        const queryInputType = data.query_input_type?.trim();
        const truncate = data.truncate?.trim();
        return {
            provider: "openai-compatible" as const,
            model: data.model?.trim() ?? "",
            endpoint: data.endpoint?.trim() ?? "",
            // dimensions is spread CONDITIONALLY (mirrors truncate/local_dtype):
            // omitting it when unset keeps the identity byte-identical for every
            // existing config, so adding this field forces no global re-embed.
            ...(data.dimensions ? { dimensions: data.dimensions } : {}),
            ...(apiKey ? { api_key: apiKey } : {}),
            ...(inputType ? { input_type: inputType } : {}),
            ...(queryInputType ? { query_input_type: queryInputType } : {}),
            ...(data.query_instruction !== undefined
                ? { query_instruction: data.query_instruction }
                : {}),
            ...(data.document_prefix !== undefined
                ? { document_prefix: data.document_prefix }
                : {}),
            ...(truncate ? { truncate } : {}),
            ...(data.max_input_tokens ? { max_input_tokens: data.max_input_tokens } : {}),
        };
    }

    return { provider: "off" as const };
});

export type EmbeddingConfig = z.infer<typeof EmbeddingConfigSchema>;
export type EmbeddingFallbackProvider = z.infer<typeof EmbeddingFallbackProviderSchema>;

export const RerankConfigSchema = z
    .object({
        provider: z
            .enum(["synapse", "remote", "off"])
            .default("synapse")
            .describe(
                "Explicit ctx_search reranker: local Synapse by default, remote for hosted scoring, or off. Projects may only select off.",
            ),
        module: z
            .string()
            .trim()
            .optional()
            .describe(
                "The Synapse module ck-mc reranks with when provider is synapse: synapse (the local module) by default, or fed:<fingerprint>:synapse for a Synapse on another paired computer, as Callosum re-exports it (the fingerprint is that computer's 32 lowercase hex characters). Read from the user config only, and only by ck-mc; a malformed value is logged once and the default applies.",
            ),
        endpoint: z
            .string()
            .trim()
            .optional()
            .describe("User-level rerank API base URL; prefix with tei+ for Hugging Face TEI."),
        model: z.string().trim().optional().describe("Hosted reranker model name."),
        api_key: z
            .string()
            .optional()
            .describe(
                "Bearer API key. In the user config it may be {env:NAME}, {file:path} or {vault:<credential id>}; {vault:} is read only when Magic Context runs as a module (ck-mc) with the CortexKit vault. None of the three expand in a project config.",
            ),
        timeout_ms: z
            .number()
            .int()
            .transform((n) => Math.max(50, Math.min(15000, n)))
            .default(1500)
            .describe(
                "Hosted request timeout in milliseconds, clamped to 50–15000; also cancelled by ctx_search's abort signal.",
            ),
        top_n: z
            .number()
            .int()
            .min(1)
            .max(20)
            .default(20)
            .describe(
                "Maximum fused candidates sent to the hosted reranker (1–20). Requests ask for a score for every submitted document; partial replies are rejected.",
            ),
    })
    .superRefine((data, ctx) => {
        if (data.provider !== "remote") return;
        for (const field of ["endpoint", "model"] as const) {
            if (!data[field])
                ctx.addIssue({
                    code: "custom",
                    path: [field],
                    message: `${field} is required when rerank.provider is remote`,
                });
        }
    })
    .describe(
        "Explicit ctx_search reranking only. Defaults to local Synapse. Hosted settings are user-level only; projects may only select off.",
    );

export type RerankConfig = z.infer<typeof RerankConfigSchema>;

export interface SubcConfig {
    connection_file: string;
}

export interface DashboardConfig {
    /** Extra OpenCode stores the dashboard reads: absolute paths to an opencode.db or its folder. */
    opencode_db_paths?: string[];
}

export interface ShadowEmbeddingConfig {
    enabled: boolean;
}

export interface MuralConfig {
    enabled: boolean;
    /** Deprecated and ignored: compress-cues takes its model from each
     *  harness's dreamer settings, like every other dreamer task. */
    model?: unknown;
}

export interface MagicContextConfig {
    /** The loader sets this to distinguish an explicit `5m` from the built-in default; users do not configure it. */
    cacheTtlConfigured?: boolean;
    enabled: boolean;
    /** User-level setting that lets a session in the canonical home directory use project memory. */
    allow_home_project: boolean;
    mural: MuralConfig;
    /** Deprecated and ignored. The loader always resolves this to "ts": every host runs the TypeScript transform. */
    transform_mode: "ts" | "rust";
    /** Deprecated and ignored. The loader always resolves this to "full_request". */
    rust_pipeline?: "full_request" | "provider";
    /** User-only opt-in for unfinished signed-thinking trigger parking and release obligations. */
    signed_thinking_hold?: "off" | "on";
    rust_provider_preparation?: boolean;
    /** User-only opt-in that lets ck-mc run the dream tasks it publishes as its own. */
    rust_background_enabled?: boolean;
    /** Auto-update the cached OpenCode plugin wrapper when a newer npm version is available.
     *  USER config only; project configs cannot disable it. Default: true. */
    auto_update?: boolean;
    /** Output language for generated Magic Context prose. USER config only. */
    language?: string;
    /** Active user-owned model profile after user/project resolution. */
    profile?: string;
    /** Named user-owned model profiles. Declarations are consumed during resolution. */
    profiles?: ConfigProfiles;
    historian?: HistorianConfig;
    dreamer?: DreamerConfig;
    smart_notes: {
        /** Enable smart-note authoring and checks for the user; read at process startup. */
        enabled: boolean;
        /** Flip ownership of authoring-compiled conditions from dreamer to retina. */
        retina_handoff: boolean;
    };
    cache_ttl: string | { default: string; [modelKey: string]: string };
    /** Preset routing for guidance and provider-visible prompt surfaces. */
    prompt_surface: PromptSurfaceConfig;
    /** User-only output-token reservation override. Zero disables reservation. */
    output_reserve?: number | { default: number; [modelKey: string]: number };
    /** Deprecated user-only window metadata path; parsed only so loaders can warn and ignore it. */
    models?: { window_overlay_path?: unknown };
    /** TUI toast lifetime in milliseconds for Magic Context notifications. Default: 5000. */
    toast_duration_ms?: number;
    execute_threshold_percentage: number | { default: number; [modelKey: string]: number };
    /** Absolute token thresholds per model. When set for a given model (or via `default`),
     *  this overrides `execute_threshold_percentage` for that model. Useful for hard caps
     *  matching provider input limits. Values above 90% × context_limit are clamped with a warning. */
    execute_threshold_tokens?: { default?: number; [modelKey: string]: number | undefined };
    protected_tokens?: number;
    protected_tags?: number;
    protected_tools: Record<string, number>;
    clear_reasoning_age?: unknown;
    keep_reasoning_tokens?: number | Record<string, number>;
    history_budget_percentage: number;
    historian_timeout_ms: number;
    commit_cluster_trigger: {
        enabled: boolean;
        min_clusters: number;
    };
    /** Per-connection SQLite tuning for Magic Context's own context.db. */
    sqlite: {
        cache_size_mb: number;
        mmap_size_mb: number;
    };
    /**
     * Keep shared-storage permissions under an external operator's control.
     * USER config only; project configs cannot weaken local data privacy.
     */
    storage: {
        enforce_private_permissions: boolean;
    };
    /**
     * Controls whether and where Magic Context augments the system prompt
     * (`## Magic Context` guidance, `<project-docs>`, `<user-profile>`,
     * sticky date) inside `experimental.chat.system.transform`.
     *
     * Internal OpenCode hidden agents (title, summary, compaction) are
     * always skipped automatically — that's a separate code path.
     */
    system_prompt_injection: {
        /** When false, NO injection happens for ANY agent — global escape hatch. */
        enabled: boolean;
        /**
         * If the agent's system prompt contains any of these substrings,
         * skip ALL Magic Context injection for that call. Lets users opt
         * specific agents out (e.g. read-only QA agents that deny our
         * `ctx_*` tools and don't need the guidance). The default marker
         * `<!-- magic-context: skip -->` is meant to be added inside the
         * user's custom agent prompt.
         */
        skip_signatures: string[];
    };
    /** Inject elapsed-time markers between user messages and date ranges on
     *  compartments so the agent has a wall-clock sense of the session.
     *  Graduated from `experimental.temporal_awareness`; default: true. */
    temporal_awareness: boolean;
    /** Debug: when true, keep the child sessions Magic Context spawns for its
     *  own subagents (historian, dreamer) instead
     *  of deleting them on success. For short-term inspection/data collection;
     *  kept sessions accumulate until manually cleared. Default false. */
    keep_subagents: boolean;
    /** Enable loopback-only diagnostic RPCs that expose memory usage and heap snapshots. */
    debug_rpc?: boolean;
    /**
     * When true (default), deterministic inoperability (schema fence, storage
     * open/migration failure) blocks the primary-session transform with a loud
     * recovery error instead of silently falling through to native compaction.
     * USER config only — project tier cannot set this. Not recommended to disable.
     */
    fail_closed_blocking: boolean;
    /**
     * Compaction-off mode gate. When `enabled` is false Magic Context stops
     * managing the context window and keeps only its knowledge layer, letting
     * the harness's native compaction (or nothing) own the window. USER config
     * only — project tier `compaction.enabled` is stripped for security.
     * Boot-resolved: changing it requires a process restart.
     */
    compaction: {
        enabled: boolean;
    };
    /** Pi-only controls for Magic Context's OpenCode-parity todowrite surface. */
    todowrite: {
        enabled: boolean;
        overlay: boolean;
    };
    /** Pi-only child-process extension controls. */
    pi?: PiConfig;
    /** Content-aware reclaim of tool output that a later call supersedes, added
     *  to the normal age-based auto-drop: superseded todowrite/ctx_reduce/meta
     *  outputs are dropped, and older edits to a file are compressed to a marker
     *  that keeps only the filePath. Only runs on a transform pass that is
     *  already rewriting the messages, so it never triggers a prompt-cache miss
     *  on its own; when off, the messages sent to the model are byte-identical to
     *  the age-based-only behavior. Experimental, opt-in, default off until cache
     *  stability is proven. */
    /** Deprecated and ignored: supersession reclaim is always on. */
    smart_drops?: unknown;
    /**
     * Age-tier caveman compression for long user/assistant text parts.
     * Graduated from `experimental.caveman_text_compression`; opt-in, default off.
     *
     * Active only for primary sessions when enabled; never for subagents.
     * Buckets eligible (outside-protected-tail) messages into four age
     * tiers by tag position — oldest 20% → ultra, next 20% → full,
     * next 20% → lite, newest 40% → untouched — and rewrites the text
     * part in place.
     * Always compresses from the original source (source_contents), so
     * tier shifts produce the same result as if the target depth were
     * applied directly to the original text.
     *
     * Disabled by default because it rewrites agent-visible history.
     */
    caveman_text_compression: {
        enabled: boolean;
        /** Text parts shorter than this (characters) are left untouched. */
        min_chars: number;
    };
    embedding: EmbeddingConfig;
    rerank?: RerankConfig;
    /** User-only connection settings for the Synapse daemon. */
    subc?: SubcConfig;
    /** Developer-only Synapse shadow lane switch. */
    shadow_embedding?: ShadowEmbeddingConfig;
    /** Desktop dashboard settings. USER config only. */
    dashboard?: DashboardConfig;
    memory: {
        enabled: boolean;
        injection_budget_tokens: number;
        auto_promote: boolean;
        retrieval_count_promotion_threshold: number;
        /** Appends a compact hint to new user messages when ctx_search finds
         *  highly-related memories, conversation, or git commits. Does NOT
         *  inject full content — just vague fragments that nudge the agent to
         *  run ctx_search for full context if relevant. Graduated from
         *  `experimental.auto_search`; enabled by default. Independent of
         *  `memory.enabled` — it can still surface conversation/git hints when
         *  the memory store is off. */
        auto_search: {
            enabled: boolean;
            /** Top hit score must exceed this threshold for the hint to fire. */
            score_threshold: number;
            /** Minimum user message length in characters (skip short prompts). */
            min_prompt_chars: number;
        };
        /** Index git commit messages from HEAD into a new ctx_search source so
         *  agents can recall recent regressions, fixes, and decisions from
         *  commit history without running git log manually. Graduated from
         *  `experimental.git_commit_indexing`; opt-in, default off. Independent
         *  of `memory.enabled`. */
        git_commit_indexing: {
            enabled: boolean;
            /** Days of history to index (default: 365) */
            since_days: number;
            /** Max commits kept per project; oldest evicted (default: 2000) */
            max_commits: number;
        };
    };
}

export const MagicContextConfigSchema = z
    .object({
        enabled: z.boolean().default(true).describe("Enable magic context (default: true)"),
        allow_home_project: z
            .boolean()
            .default(false)
            .describe(
                "Allow Magic Context sessions launched from the exact canonical home directory. A non-git home uses its deterministic dir: identity; a home repository uses its git: identity. USER-LEVEL ONLY: project config is ignored. The home identity is excluded from registry seed exports, never resolves descendants by containment, and cannot join a workspace.",
            ),
        mural: z
            .object({
                enabled: z.boolean().default(false),
                model: z
                    .unknown()
                    .optional()
                    .describe(
                        "Deprecated: ignored. compress-cues now uses the dreamer model for each harness, like every other dreamer task; override it with dreamer.opencode.tasks.compress-cues.model (or the pi/omp equivalent). Remove this key; it no longer does anything.",
                    )
                    .meta({ deprecated: true }),
            })
            .default({ enabled: false })
            .describe(
                "Experimental mural: a single deterministically-rendered image of project memories that did not fit the context budget. Cues are compressed per-memory by the compress-cues dreamer task.",
            ),
        transform_mode: z
            .enum(["ts", "rust"])
            .default("ts")
            .describe(
                "Deprecated: ignored. Magic Context always runs its TypeScript transform; sessions on the Rust step contract are served by the CortexKit bridge. Remove this key; it no longer does anything.",
            )
            .meta({ deprecated: true }),
        rust_pipeline: z
            .enum(["full_request", "provider"])
            .default("full_request")
            .describe(
                "Deprecated: ignored. The in-tree Rust provider pipeline is no longer selectable; sessions on the Rust step contract are served by the CortexKit bridge. Remove this key; it no longer does anything.",
            )
            .meta({ deprecated: true }),
        signed_thinking_hold: z
            .enum(["off", "on"])
            .default("off")
            .describe(
                "Experimental, user-level only: park withheld signed-thinking triggers and release them on a later safe pass. Off by default; existing thinking-binding protections remain enabled.",
            ),
        rust_provider_preparation: z
            .boolean()
            .default(false)
            .describe(
                "Experimental, user-level only: consume revision-matched provider hook preparation; disabled by default pending byte/state and timing review.",
            ),
        rust_background_enabled: z
            .boolean()
            .default(false)
            .describe(
                "Experimental, user-level only: let the ck-mc module run the dream tasks it publishes as its own. A host attached to ck-mc then skips exactly those tasks; every other task, and every task on a host without ck-mc, keeps running here. Off by default.",
            ),
        auto_update: z
            .boolean()
            .optional()
            .describe(
                "Enable automatic npm self-update checks for the OpenCode plugin. Security: USER-only in config loader, so hostile project configs cannot suppress updates.",
            ),
        language: z
            .string()
            .trim()
            .toLowerCase()
            .refine(
                (s) => isValidLanguageCode(s),
                'language must be a 2-letter ISO 639-1 code (e.g. "tr", "es", "de")',
            )
            .optional()
            .describe(
                "Output language for Magic Context's generated content and guidance, as a " +
                    '2-letter ISO 639-1 code (e.g. "tr", "es", "de", "ja", "pt"). When set, the ' +
                    "historian, dreamer, and the agent-guidance block instruct the model to " +
                    "write its PROSE in this language while keeping all structural tokens (XML tags, " +
                    "the five memory category names, code identifiers, file paths) in English. " +
                    "USER-LEVEL ONLY (ignored in project config for security). Unset = today's " +
                    "behavior (model mirrors the conversation; English scaffolding). Changing it " +
                    "triggers one cache re-materialization; existing compartments/memories keep their " +
                    "original language until naturally rewritten.",
            ),
        profile: z
            .string()
            .trim()
            .min(1)
            .optional()
            .describe(
                "Select a named user-owned model profile. A valid project name overrides this user default; an empty string, null, or other non-string project value is ignored with a warning so the user selection still applies. Unknown names warn and use the base configuration.",
            ),
        profiles: ConfigProfilesSchema.optional().describe(
            "User-level named model profiles. Profiles may set model and fallback_models in historian and dreamer blocks, plus variant for OpenCode and Broca or thinking_level for Pi and OMP. They cannot set task execution policy, including timeout_minutes. Project configs may select a name but cannot define profiles.",
        ),
        historian: HistorianConfigSchema.describe(
            "Historian metadata plus independent strict OpenCode, Pi, OMP, and Broca execution blocks. Other historian metadata remains at historian. TypeScript hosts do not resolve models from historian.broca, which configures ck-mc's Broca session runner. Model, fallback_models, variant, and thinking_level belong in the matching harness block.",
        ),
        dreamer: DreamerConfigSchema.optional().describe(
            "Dreamer metadata and scheduling plus independent strict OpenCode, Pi, and OMP execution blocks. schedule and promotion_threshold stay at dreamer.tasks; model, fallback_models, variant, thinking_level, and timeout_minutes belong only in the matching harness block. Each task follows the setting it serves: memory tasks need memory.enabled, evaluate-smart-notes needs smart_notes.enabled, review-user-memories needs its schedule, maintain-docs only a runnable dreamer.",
        ),
        smart_notes: z
            .object({
                enabled: z
                    .boolean()
                    .default(true)
                    .describe(
                        "Enable smart-note authoring and condition evaluation. Needs a runnable dreamer, which evaluates the conditions: with dreamer.disable true (or no dreamer block) ctx_note offers no surface_condition whatever this says. User-level only: tool definitions are process-wide. Changes require a host restart and rebuild each session's cached prompt once. Pending notes remain stored and unchecked; already-ready notes still surface.",
                    ),
                retina_handoff: z
                    .boolean()
                    .default(false)
                    .describe(
                        "When true, dreamer skips smart notes whose surface conditions compiled to retina provider configs at authoring time. Default false keeps both paths active until the retina consumer is deployed.",
                    ),
            })
            .default({ enabled: true, retina_handoff: false })
            .describe("Smart-note ownership transition controls."),
        cache_ttl: z
            .union([z.string(), z.object({ default: z.string() }).catchall(z.string())])
            .default("5m")
            .describe(
                'How long Magic Context assumes the provider\'s cached prefix stays valid. It does not change the provider\'s actual cache lifetime, and it triggers no rebuild or fold: after an expiry the next request replays the same bytes. Magic Context uses it for diagnostics and, on OpenCode 2, to time an idle checkpoint in the host\'s session store (the experimental Rust transform still rebuilds on it). String (e.g. "5m", "1h", "30s") or per-model object ({ default: "5m", "provider/model": "1h", "provider/*": "never" }); keys resolve most-specific first (exact provider/model, bare model ID, shorter dash-prefixes, then the provider/* wildcard, then default). User and project settings, including an explicit "5m" or object default, apply on the next pass. Only built-in defaults are frozen per session, including across restarts: when unset, GPT-5.6 and later (including gpt-6*, through any provider prefix) use 30m, other models use 5m. /ctx-status shows the effective TTL and whether it comes from your config or a frozen built-in default. Editing the TTL never rewrites prompt bytes. OpenAI documents at least 30 minutes since the latest write or reuse: https://developers.openai.com/api/docs/guides/prompt-caching (Cache lifetime and Summary of model differences). Set to "never" to mean MC never assumes expiry (for a provider cache that an external cache-keep tool keeps warm). Provider-side extended TTL is a separate request-level concern (cache_control: { ttl } in the request body).',
            ),
        prompt_surface: PromptSurfaceConfigSchema.default({ default: "full" }).describe(
            "Prompt-surface presets: default is full; models use bare model IDs, provider/model, or provider/* routing keys. Guidance and tool-description overrides are user-level only. OpenCode 1.x, Pi, and OMP register tool descriptions once per process (they follow the default preset). OpenCode 2 rewrites the five ctx_* descriptions per request from the draft model.",
        ),
        output_reserve: z
            .union([
                z.number().min(0),
                z.object({ default: z.number().min(0) }).catchall(z.number().min(0)),
            ])
            .optional()
            .describe(
                'User-only output-token reservation override. Number or per-model object ({ default: 16384, "provider/model": 8192 }); 0 disables reservation. Takes precedence over every derived source: an explicit value here always wins against catalog output limits, provider window-geometry facts, and the 25%-of-context fallback (usable window = context window minus this reserve). When unset, Magic Context reserves the catalog output limit (capped at 25% of context) for shared-window providers and keeps proven separate-quota Google/Gemini windows unchanged.',
            ),
        models: z
            .object({
                window_overlay_path: z
                    .unknown()
                    .optional()
                    .describe(
                        "Deprecated: ignored. Fusiform no longer publishes window-overlay data, so this setting no longer changes model window geometry. Remove this key.",
                    )
                    .meta({ deprecated: true }),
            })
            .optional()
            .describe("Deprecated user-only Fusiform window-overlay settings; ignored."),
        toast_duration_ms: z
            .number()
            .min(0)
            .max(60_000)
            .default(5_000)
            .describe(
                "TUI toast lifetime in milliseconds for Magic Context notifications. Set to 0 to disable Magic Context toasts entirely (min: 0, max: 60000, default: 5000)",
            ),
        execute_threshold_percentage: z
            .union([
                z.number().min(20).max(90, EXECUTE_THRESHOLD_CAP_MESSAGE),
                z
                    .object({ default: z.number().min(20).max(90, EXECUTE_THRESHOLD_CAP_MESSAGE) })
                    .catchall(z.number().min(20).max(90, EXECUTE_THRESHOLD_CAP_MESSAGE)),
            ])
            .default(DEFAULT_EXECUTE_THRESHOLD_PERCENTAGE)
            .describe(
                'Context usage above which a pass counts as an execute pass. Queued drops and cleanup then apply on the next rewrite of the cached prompt (a new summary, a fold, /ctx-flush, or high pressure); the threshold does not start a rewrite for every queued drop. Number or per-model object ({ default: 65, "provider/model": 45 }). Values above 90 are rejected because the runtime caps at 90% of the output-reserved safe window (MAX_EXECUTE_THRESHOLD). Default: DEFAULT_EXECUTE_THRESHOLD_PERCENTAGE',
            ),
        execute_threshold_tokens: z
            .object({
                default: z.number().min(5_000).max(2_000_000).optional(),
            })
            .catchall(z.number().min(5_000).max(2_000_000))
            .optional()
            .describe(
                "Absolute token thresholds per model. When matched, overrides execute_threshold_percentage for that model. Accepts `default` for all models or per-model keys. Values above 90% × context_limit are clamped with a warning log. Min 5_000, max 2_000_000.",
            ),
        protected_tokens: z
            .number()
            .int()
            .min(PROTECTED_TOKENS_MIN)
            .max(1_000_000)
            .optional()
            .describe(
                "Positive integer token floor to protect from automatic reclaim (min: 4_000, max: 1_000_000). When omitted, the derived default is clamp(round(0.05 × usableSoft), min(16_000, round(0.08 × usableSoft)), 64_000).",
            ),
        protected_tags: z
            .unknown()
            .optional()
            .describe(
                "Deprecated: number of recent tags to protect. Ignored for behaviour; use protected_tokens instead.",
            )
            .meta({ deprecated: true }),
        clear_reasoning_age: z
            .unknown()
            .optional()
            .describe("Deprecated and ignored. Use keep_reasoning_tokens instead.")
            .meta({ deprecated: true }),
        keep_reasoning_tokens: z
            .union([
                z.number().int().min(0).max(1_000_000),
                z
                    .object({ default: z.number().int().min(0).max(1_000_000).optional() })
                    .catchall(z.number().int().min(0).max(1_000_000)),
            ])
            .optional()
            .describe(
                "Reasoning tokens to keep on rebuilding passes. Number or per-model object; exact, shorter model keys, provider/*, then default. Omitted: fixed 10,000. 0 removes all eligible historical reasoning; newest and exempt steps always stay.",
            ),
        history_budget_percentage: z
            .number()
            .min(0.05)
            .max(0.5)
            .default(DEFAULT_HISTORY_BUDGET_PERCENTAGE)
            .describe(
                "Fraction of usable context (context_limit × execute_threshold) reserved for the session history block (default: 0.15)",
            ),
        historian_timeout_ms: z
            .number()
            .min(60_000)
            .default(DEFAULT_HISTORIAN_TIMEOUT_MS)
            .describe(
                "Timeout for each historian prompt call, in milliseconds (default: 600000). It applies to the TypeScript historian, and to historian runs the ck-mc module queues for this host to answer. No effect while historian.disable is true or compaction.enabled is false.",
            ),
        commit_cluster_trigger: z
            .object({
                enabled: z
                    .boolean()
                    .default(true)
                    .describe("Enable commit-cluster based historian triggering (default: true)"),
                min_clusters: z
                    .number()
                    .min(1)
                    .default(3)
                    .describe(
                        "Minimum commit clusters required to trigger historian (min: 1, default: 3)",
                    ),
            })
            .default({ enabled: true, min_clusters: 3 })
            .describe(
                "Commit-cluster trigger: fire historian when enough commit clusters accumulate in the unsummarized tail. A historian setting kept at the top level for compatibility; no effect while historian.disable is true or compaction.enabled is false.",
            ),
        system_prompt_injection: z
            .object({
                enabled: z
                    .boolean()
                    .default(true)
                    .describe(
                        "When false, NO injection happens for ANY agent — global escape hatch. (default: true)",
                    ),
                skip_signatures: z
                    .array(z.string())
                    .default(["<!-- magic-context: skip -->"])
                    .describe(
                        "Substring opt-out list. If the agent's system prompt contains any of these strings, skip ALL Magic Context injection for that call. Default \"<!-- magic-context: skip -->\" is meant to be added inside a user's custom agent prompt to opt that agent out.",
                    ),
            })
            .default({
                enabled: true,
                skip_signatures: ["<!-- magic-context: skip -->"],
            })
            .describe(
                "Controls whether and where Magic Context augments the system prompt. Lets users opt specific agents out of the Magic Context guidance and the surrounding project-docs / user-profile blocks. OpenCode's internal hidden agents — title, summary, and compaction — are always skipped automatically.",
            ),
        // v2: the LLM compressor was removed — deterministic decay-tier rendering
        // (decay-render.ts) replaces it, so there are no compressor knobs. A
        // leftover `compressor` block in an existing config is silently ignored
        // (the schema strips unknown keys).
        sqlite: z
            .object({
                cache_size_mb: z
                    .number()
                    .min(2)
                    .max(2048)
                    .default(64)
                    .describe(
                        "Page-cache size in MiB per connection (PRAGMA cache_size). Larger keeps more hot pages resident, cutting re-reads on repeated full-table scans. (min 2, max 2048, default 64)",
                    ),
                mmap_size_mb: z
                    .number()
                    .min(0)
                    .max(8192)
                    .default(0)
                    .describe(
                        "Memory-mapped I/O size in MiB (PRAGMA mmap_size). 0 disables mmap (SQLite default). Raising it can cut read overhead on large DBs at the cost of address space. (min 0, max 8192, default 0)",
                    ),
            })
            .default({ cache_size_mb: 64, mmap_size_mb: 0 })
            .describe(
                "SQLite connection tuning for Magic Context's own context.db. These are per-connection PRAGMAs applied at open; they do not change the schema or what is stored.",
            ),
        storage: z
            .object({
                enforce_private_permissions: z
                    .boolean()
                    .default(true)
                    .describe(
                        "When true (default), Magic Context creates and re-tightens its TypeScript-mode storage directories to owner-only 0700 and storage files to owner-only 0600. Set false only for a deliberate trusted-group deployment whose operator manages those files externally; in TypeScript mode Magic Context then skips its own creation modes and recursive tightening. In Rust transform mode, ck-mc's store library always keeps the shared data directory owner-only 0700, regardless of this setting. USER-LEVEL ONLY — ignored in project config for security. On Windows, POSIX chmod modes are already meaningless, so this setting is a no-op.",
                    ),
            })
            .default({ enforce_private_permissions: true })
            .describe(
                "Storage permission policy. The default keeps session content and memories owner-private. Disabling enforcement is for trusted shared-group storage managed externally; TypeScript mode follows that policy, but Rust transform mode always keeps its shared data directory owner-only because ck-mc's store library enforces it.",
            ),
        rerank: RerankConfigSchema.optional(),
        embedding: EmbeddingConfigSchema.default({
            provider: "local",
            model: DEFAULT_LOCAL_EMBEDDING_MODEL,
            local_runtime: "auto",
        }).describe("Embedding provider configuration"),
        subc: z
            .object({
                connection_file: z
                    .string()
                    .trim()
                    .min(1)
                    .transform(expandConfigPath)
                    .describe("Path to the owner-only subc connection file."),
            })
            .optional()
            .describe("User-only Synapse daemon connection settings."),
        dashboard: z
            .object({
                opencode_db_paths: z
                    .array(DashboardStorePathSchema)
                    .optional()
                    .describe(
                        "Extra OpenCode session stores the desktop dashboard reads, besides your own OpenCode store and the CortexKit runner's stores (which it finds by itself). Each entry is an absolute path to an opencode.db file or to the folder that holds it; Windows paths such as C:\\Users\\me\\opencode work too. Relative paths and {env:}/{file:} tokens are refused. The dashboard only reads these files. USER-LEVEL ONLY — ignored in project config for security.",
                    ),
            })
            .optional()
            .describe(
                "Desktop dashboard settings. USER-LEVEL ONLY: a project config cannot point the dashboard at files.",
            ),
        shadow_embedding: z
            .object({
                enabled: z
                    .boolean()
                    .default(false)
                    .describe("Developer-only Synapse shadow embedding lane switch."),
            })
            .default({ enabled: false })
            .describe("Developer-only Synapse shadow embedding lane."),
        temporal_awareness: z
            .boolean()
            .default(true)
            .describe(
                'Inject wall-clock gap markers (<!-- +Xm -->) between user messages where > 5 min elapsed since the previous message, and add compact date ranges to compartment headings. Gives the agent a sense of session pacing and "how long ago" across multi-day sessions. Graduated from experimental.temporal_awareness; default: true (set false to opt out).',
            ),
        keep_subagents: z
            .boolean()
            .default(false)
            .describe(
                "Debug: keep every settled Magic Context child session instead of deleting it after success: historian, all Dreamer tasks, smart-note evaluation and compilation, user-memory review, and memory migration. Kept Dreamer children can contain memory-pool text and user messages from other sessions of the same operator; their full transcript (prompt, tool calls, token usage, output) stays in the host session store. Kept sessions accumulate until manually cleared; leave false for normal use. Requires a restart to take effect. On OpenCode 2, one hidden session holds many runs; it is kept once any of its runs settled, and only a Dreamer session none of whose runs settled is still deleted.",
            ),
        debug_rpc: z
            .boolean()
            .default(false)
            .describe(
                "Developer-only: enable authenticated loopback RPCs for memory counters and heap snapshots. Disabled by default. USER-LEVEL ONLY and requires a restart.",
            ),
        fail_closed_blocking: z
            .boolean()
            .default(true)
            .describe(
                "When Magic Context cannot operate (schema fence mismatch, storage open/migration failure), block the primary-session prompt with a loud recovery error instead of silently degrading to native compaction. Default true. Set false only to restore the old degrade-silently behavior (not recommended). USER-LEVEL ONLY — ignored in project config for security. Requires a restart.",
            ),
        compaction: z
            .object({
                enabled: z
                    .boolean()
                    .default(true)
                    .describe(
                        "When false, Magic Context stops managing the context window and keeps its knowledge layer: memory and docs/user-profile/key-files injection through additive m[0]/m[1], raw-message FTS indexing, dreamer, notes, ctx_search, ctx_expand, ctx_memory, and /ctx-embed remain available. MC's historian/compartment preparation, tagging, markers, pruning, folding, drops, strips, splicing, synthetic context-management todos, temporal markers, nudges, and fail-closed blocking stop; ctx_expand remains a knowledge-surface tool. fail_closed_blocking is inert: a transform failure passes the input messages through without blocking or cancelling. This setting does not enable native compaction: OpenCode's compaction.auto / compaction.prune or Pi's equivalent owns the window, or nothing does. MC's compaction.enabled in magic-context.jsonc is distinct from OpenCode's compaction.auto / compaction.prune in opencode.jsonc; they are different files and different owners. On the first turn after disabling, a long session may trigger one native compaction cycle; MC removes only its own marker boundary, leaves native boundaries and stored compartments intact, and does no pre-trimming mitigation. Marker cleanup is lazy per session, so an unresumed session is cleaned when it is next resumed. If compaction is enabled again, run /ctx-wrapup when the historian is runnable to catch up. OpenCode peer verification against v1.18.4 confirms native compaction covers child sessions: subagents receive additive memory/docs injection and no MC reclaim in this mode, so keep subagent tasks small or leave compaction.enabled on for long subagent runs. This is boot-resolved and requires a process restart; project-tier compaction.enabled is stripped so a cloned repository cannot disable the user's setting. The sidebar reports raw usage as Context: <pct>% · native compaction or Context: <pct>% · no active compaction and does not show an MC execute-threshold fill. /ctx-wrapup, /ctx-recomp, and /ctx-flush refuse without context-management side effects; /ctx-embed remains functional. Raw content hidden by a native boundary before Magic Context's first pass is not retroactively indexed.",
                    ),
            })
            .default({ enabled: true })
            .describe(
                "Compaction-off mode gate. Default true (MC manages the context window as today). Set compaction.enabled=false to keep the knowledge layer while letting native compaction (or nothing) own the window. Boot-resolved; requires a restart to change.",
            ),
        todowrite: z
            .object({
                enabled: z
                    .boolean()
                    .default(false)
                    .describe(
                        "Pi only: off by default. Set todowrite.enabled=true to register Magic Context's todowrite task-list tool and /todos command. OpenCode ships its own built-in todowrite; this setting has no effect there.",
                    ),
                overlay: z
                    .boolean()
                    .default(true)
                    .describe(
                        "Pi only: show the persistent todo overlay above the editor while tasks are active.",
                    ),
            })
            .default({ enabled: false, overlay: true })
            .describe(
                "Pi-only todowrite tool and overlay controls. Pi registers tools and widgets at extension boot, so changing this after /cd requires /reload or restart.",
            ),
        pi: PiConfigSchema.describe(
            "Pi-only child-process extension controls. This setting is user-level only; project configuration cannot choose which extensions a user's subagent children load.",
        ),
        smart_drops: z
            .unknown()
            .optional()
            .describe(
                "Deprecated: ignored. Content-aware supersession reclaim is always on, only on passes already rebuilding the cache. Remove this key; it no longer does anything.",
            )
            .meta({ deprecated: true }),
        protected_tools: z
            .record(z.string(), z.number().int().nonnegative())
            .default({ ...DEFAULT_PROTECTED_TOOLS })
            .transform((map) => mergeProtectedTools(map))
            .describe(
                "Keep each tool's newest N still-active results in every automatic drop lane (issue 621). User and project maps merge over defaults {todowrite: 1, ctx_reduce: 3}; 0 turns protection off. Names are case-insensitive and ignore leading mcp_. Holds even at 95% pressure, with no byte cap: large protected outputs can reach refusal sooner. Queued drops, from the agent or historian publication, are held until newer calls displace the result and a later cache-rebuilding pass applies them. The historian's summary is unaffected; the raw result leaves at the next fold. Frozen strips are unaffected. Changes and rotation never originate a bust; dropped results are never restored.",
            ),
        caveman_text_compression: z
            .object({
                enabled: z
                    .boolean()
                    .default(false)
                    .describe(
                        "Apply deterministic caveman-style text compression to old conversation text. Active for primary sessions when enabled; never for subagents. Compresses user/assistant text in oldest-first tiers: ultra (oldest 20%), full, lite, untouched (newest 40%).",
                    ),
                min_chars: z
                    .number()
                    .min(100)
                    .max(10000)
                    .default(500)
                    .describe(
                        "Text parts shorter than this (characters) stay untouched. Min 100, max 10000. Default: 500.",
                    ),
            })
            .default({ enabled: false, min_chars: 500 })
            .describe(
                "Age-tier caveman compression for long user/assistant text parts. Active for primary sessions when enabled; never for subagents. Oldest 20% of eligible tags (outside protected tail) go to ultra, next 20% to full, next 20% to lite, newest 40% untouched. Graduated from experimental.caveman_text_compression; opt-in, default off (lossy).",
            ),
        memory: z
            .object({
                enabled: z
                    .boolean()
                    .default(true)
                    .describe(
                        "Enable cross-session project memory (default: true). Also gates the dreamer's project-memory tasks: while false, map-memories, verify, verify-broad, curate, compress-cues, classify-memories, retrospective, promote-primers and refresh-primers neither run on schedule nor through /ctx-dream; maintain-docs, evaluate-smart-notes and review-user-memories still run. memory.auto_search and memory.git_commit_indexing do not depend on it. Does not affect history embedding or semantic ctx_search over session history; set embedding.provider to 'off' to stop all embedding.",
                    ),
                injection_budget_tokens: z
                    .number()
                    .min(500)
                    .max(20000)
                    .default(4000)
                    .describe(
                        "Token budget for memory injection on session start (min: 500, max: 20000, default: 4000)",
                    ),
                auto_promote: z
                    .boolean()
                    .default(true)
                    .describe(
                        "Automatically promote eligible session facts into memory (default: true). No effect while memory.enabled is false.",
                    ),
                retrieval_count_promotion_threshold: z
                    .number()
                    .min(1)
                    .default(3)
                    .describe(
                        "Currently has no effect: no code reads this value, and memories are not promoted to permanent by retrieval count. Kept so existing configs stay valid (min: 1, default: 3).",
                    ),
                auto_search: z
                    .object({
                        enabled: z
                            .boolean()
                            .default(true)
                            .describe(
                                "Automatically append a compact <ctx-search-hint> to eligible user messages when relevant memories, conversation, or commits are found. Graduated from experimental.auto_search; on by default (set false to opt out). Independent of memory.enabled despite its place under memory: with memory off it still searches past conversation and commits, only the memory source is skipped.",
                            ),
                        score_threshold: z
                            .number()
                            .min(0.3)
                            .max(0.95)
                            .default(0.6)
                            .describe(
                                "Top hit score must exceed this threshold for the hint to fire (min: 0.3, max: 0.95, default: 0.60)",
                            ),
                        min_prompt_chars: z
                            .number()
                            .min(5)
                            .max(500)
                            .default(20)
                            .describe(
                                "Skip hint when user message is shorter than this (min: 5, max: 500, default: 20)",
                            ),
                    })
                    .default({ enabled: true, score_threshold: 0.6, min_prompt_chars: 20 })
                    .describe(
                        "Auto-search hint: transform-time ctx_search on each new user message; when the top hit clears the threshold, append a compact <ctx-search-hint> block of vague fragments to that user message. Does NOT inject full content. Graduated from experimental.auto_search; enabled by default (set enabled: false to opt out). Independent of memory.enabled despite its place under memory: with memory off it still searches past conversation and commits.",
                    ),
                git_commit_indexing: z
                    .object({
                        enabled: z
                            .boolean()
                            .default(false)
                            .describe(
                                "Index HEAD git commits for ctx_search (git_commit source). Graduated from experimental.git_commit_indexing; opt-in, default off. Independent of memory.enabled despite its place under memory.",
                            ),
                        since_days: z
                            .number()
                            .min(7)
                            .max(3650)
                            .default(365)
                            .describe(
                                "Days of HEAD history to index (min: 7, max: 3650, default: 365)",
                            ),
                        max_commits: z
                            .number()
                            .min(100)
                            .max(20000)
                            .default(2000)
                            .describe(
                                "Max commits kept per project; oldest evicted (min: 100, max: 20000, default: 2000)",
                            ),
                    })
                    .default({ enabled: false, since_days: 365, max_commits: 2000 })
                    .describe(
                        "Index git commit messages from HEAD into ctx_search. Commits become a 4th searchable source alongside memories and session history. Graduated from experimental.git_commit_indexing; opt-in, default off (per-project embedding cost). Independent of memory.enabled despite its place under memory.",
                    ),
            })
            .default({
                enabled: true,
                injection_budget_tokens: 4000,
                auto_promote: true,
                retrieval_count_promotion_threshold: 3,
                auto_search: { enabled: true, score_threshold: 0.6, min_prompt_chars: 20 },
                git_commit_indexing: { enabled: false, since_days: 365, max_commits: 2000 },
            })
            .describe(
                "Cross-session memory configuration. auto_search and git_commit_indexing sit here for history but work with memory.enabled false.",
            ),
    })
    .transform((data): MagicContextConfig => {
        return {
            ...data,
            protected_tags: data.protected_tags as number | undefined,
        };
    });

/** Settings whose fresh values can be used by later agent runs without changing rendered prompt bytes. */
export const LIVE_RELOAD_CONFIG_PATHS = [
    "cache_ttl",
    "toast_duration_ms",
    "historian.opencode.model",
    "historian.opencode.fallback_models",
    "historian.opencode.variant",
    "historian.pi.model",
    "historian.pi.fallback_models",
    "historian.pi.thinking_level",
    "historian.omp.model",
    "historian.omp.fallback_models",
    "historian.omp.thinking_level",
    "historian.broca.model",
    "historian.broca.fallback_models",
    "historian.broca.variant",
    "historian.two_pass",
    "historian.turn_two",
    "historian.expand_tools",
    "historian.maxTokens",
    "historian_timeout_ms",
    "commit_cluster_trigger.enabled",
    "commit_cluster_trigger.min_clusters",
    "memory.auto_promote",
    "rust_background_enabled",
    "dreamer.disable",
    "dreamer.maxTokens",
    "dreamer.opencode.model",
    "dreamer.opencode.fallback_models",
    "dreamer.opencode.variant",
    "dreamer.opencode.tasks",
    "dreamer.pi.model",
    "dreamer.pi.fallback_models",
    "dreamer.pi.thinking_level",
    "dreamer.pi.tasks",
    "dreamer.omp.model",
    "dreamer.omp.fallback_models",
    "dreamer.omp.thinking_level",
    "dreamer.omp.tasks",
    "dreamer.tasks.map-memories.schedule",
    "dreamer.tasks.verify.schedule",
    "dreamer.tasks.verify-broad.schedule",
    "dreamer.tasks.curate.schedule",
    "dreamer.tasks.compress-cues.schedule",
    "dreamer.tasks.classify-memories.schedule",
    "dreamer.tasks.retrospective.schedule",
    "dreamer.tasks.retrospective.recency_days",
    "dreamer.tasks.maintain-docs.schedule",
    "dreamer.tasks.evaluate-smart-notes.schedule",
    "dreamer.tasks.review-user-memories.schedule",
    "dreamer.tasks.review-user-memories.promotion_threshold",
    "dreamer.tasks.promote-primers.schedule",
    "dreamer.tasks.promote-primers.promotion_threshold",
    "dreamer.tasks.refresh-primers.schedule",
    "memory.git_commit_indexing.enabled",
    "memory.git_commit_indexing.since_days",
    "memory.git_commit_indexing.max_commits",
] as const;

// Mark the input schema nodes, not their parsed defaults, so the JSON schema,
// runtime projection, docs and dashboard all share one policy source.
for (const path of LIVE_RELOAD_CONFIG_PATHS) {
    let node: z.ZodType = MagicContextConfigSchema._def.in as z.ZodType;
    for (const part of path.split(".")) {
        while (
            node instanceof z.ZodOptional ||
            node instanceof z.ZodDefault ||
            node instanceof z.ZodNullable
        ) {
            node = node.unwrap() as z.ZodType;
        }
        if (!(node instanceof z.ZodObject) || !(part in node.shape)) {
            throw new Error(`Unknown live config path: ${path}`);
        }
        node = node.shape[part] as z.ZodType;
    }
    z.globalRegistry.add(node, { ...node.meta(), "x-mc-live-reload": true });
}

/**
 * Derived default protected_tokens formula:
 * clamp(round(0.05 × usableSoft), min(16000, round(0.08 × usableSoft)), 64000)
 *
 * Sizing table:
 *   100k -> 8,000
 *   200k -> 16,000
 *   372k -> 18,600
 *   872k -> 43,600
 *   1M   -> 50,000
 */
export function deriveDefaultProtectedTokens(usableSoft: number): number {
    const clampedUsable = Math.max(0, usableSoft);
    const lowerBound = Math.min(16_000, Math.round(0.08 * clampedUsable));
    const target = Math.round(0.05 * clampedUsable);
    return Math.min(64_000, Math.max(lowerBound, target));
}
