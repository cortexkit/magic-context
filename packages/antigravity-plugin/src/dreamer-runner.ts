/**
 * Antigravity Dreamer runner — runs on-demand memory maintenance tasks
 * (`verify`, `curate`, `classify-memories`, `map-memories`, `retrospective`,
 * `maintain-docs`, `promote-primers`, `refresh-primers`, `evaluate-smart-notes`,
 * `review-user-memories`) for a project using `AntigravitySubagentRunner`.
 */

import type { MagicContextPluginConfig } from "@magic-context/core/config";
import {
	CANONICAL_DREAM_TASKS,
	type DreamTaskName,
} from "@magic-context/core/features/magic-context/dreamer/task-registry";
import { getMemoriesByProject } from "@magic-context/core/features/magic-context/memory/storage-memory";
import { getPendingSmartNotes } from "@magic-context/core/features/magic-context/storage";
import { sessionLog } from "@magic-context/core/shared/logger";
import { resolveDreamerTaskModel } from "@magic-context/core/shared/model-resolution";
import type { Database } from "@magic-context/core/shared/sqlite";
import type { SubagentRunner } from "@magic-context/core/shared/subagent-runner";
import { AntigravitySubagentRunner } from "./subagent-runner";

export interface AntigravityDreamResult {
	ok: boolean;
	task: string;
	model?: string;
	summary: string;
	error?: string;
}

const VALID_TASKS = new Set<string>([...CANONICAL_DREAM_TASKS]);

function buildDreamPromptForAntigravity(args: {
	db: Database;
	projectIdentity: string;
	projectDir: string;
	task: string;
}): { systemPrompt: string; userMessage: string } {
	const memories = getMemoriesByProject(args.db, args.projectIdentity).filter(
		(m) => m.status === "active",
	);
	const memoryLines = memories
		.slice(0, 80)
		.map(
			(m) =>
				`- #${m.id} [${m.category}] (verify=${m.verificationStatus}): ${m.content.replace(/\s+/g, " ").trim()}`,
		)
		.join("\n");

	const pendingSmartNotes = getPendingSmartNotes(args.db, args.projectIdentity);
	const noteLines = pendingSmartNotes
		.map((n) => `- #${n.id}: condition="${n.surfaceCondition ?? ""}" | ${n.content}`)
		.join("\n");

	const systemPrompt = [
		`You are the Magic Context Dreamer running task "${args.task}" for project ${args.projectIdentity} (${args.projectDir}).`,
		"You have access to the project repository and Magic Context MCP tools (ctx_memory, ctx_note, ctx_search).",
		"Verify facts carefully against the actual codebase before changing anything.",
		"Be concise and return a clear summary of findings and actions taken.",
	].join("\n");

	const userMessage = [
		`Run Dreamer maintenance task: **${args.task}**`,
		"",
		`Project directory: ${args.projectDir}`,
		`Active memories (${memories.length}):`,
		memoryLines || "(none)",
		...(args.task === "evaluate-smart-notes"
			? ["", `Pending smart notes (${pendingSmartNotes.length}):`, noteLines || "(none)"]
			: []),
		"",
		"Perform the maintenance pass and summarize what was verified, updated, merged, or archived.",
	].join("\n");

	return { systemPrompt, userMessage };
}

export async function runAntigravityDreamTask(options: {
	db: Database;
	projectIdentity: string;
	projectDir: string;
	sessionId: string;
	config: MagicContextPluginConfig;
	task?: string;
	runner?: SubagentRunner;
}): Promise<AntigravityDreamResult> {
	const taskName = (options.task?.trim() || "verify") as DreamTaskName;
	if (!VALID_TASKS.has(taskName)) {
		return {
			ok: false,
			task: taskName,
			summary: "",
			error: `Unknown dreamer task "${taskName}". Valid tasks: ${[...VALID_TASKS].join(", ")}`,
		};
	}

	if (options.config.dreamer?.disable === true) {
		return {
			ok: false,
			task: taskName,
			summary: "",
			error: "Dreamer is disabled in magic-context.jsonc (dreamer.disable = true).",
		};
	}

	const resolved = resolveDreamerTaskModel({
		config: options.config,
		harness: "antigravity",
		task: taskName,
	});
	if (!resolved.primary) {
		return {
			ok: false,
			task: taskName,
			summary: "",
			error: "No dreamer.antigravity.model configured in magic-context.jsonc.",
		};
	}

	const { systemPrompt, userMessage } = buildDreamPromptForAntigravity({
		db: options.db,
		projectIdentity: options.projectIdentity,
		projectDir: options.projectDir,
		task: taskName,
	});

	const runner = options.runner ?? new AntigravitySubagentRunner({ db: options.db });
	const timeoutMs = (resolved.timeoutMinutes ?? 10) * 60 * 1_000;
	const result = await runner.run({
		agent: "dreamer",
		systemPrompt,
		userMessage,
		model: resolved.primary.model,
		thinkingLevel: resolved.primary.qualifier,
		fallbackModels: resolved.fallbacks,
		timeoutMs,
		cwd: options.projectDir,
		accountingSessionId: options.sessionId,
		accountingModelConfigKey: resolved.primary.sourceConfigKey,
		accountingSubagent: "dreamer",
		accountingTask: taskName,
	});

	if (!result.ok) {
		sessionLog(options.sessionId, `antigravity dreamer(${taskName}) failed: ${result.error}`);
		return {
			ok: false,
			task: taskName,
			summary: "",
			error: result.error,
		};
	}

	return {
		ok: true,
		task: taskName,
		model: typeof result.meta?.model === "string" ? result.meta.model : resolved.primary.model,
		summary: result.assistantText,
	};
}
