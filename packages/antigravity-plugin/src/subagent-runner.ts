/**
 * Antigravity SubagentRunner — executes Historian and Dreamer child completions
 * via `agy --print --output-format json --disable-slash-commands`.
 *
 * Key safety guarantees:
 *   1. Sets `MAGIC_CONTEXT_SUBAGENT=1` in child env so Antigravity lifecycle hooks
 *      immediately no-op and can never recurse.
 *   2. Supports ordered `fallback_models` and per-entry `effort` qualifiers.
 *   3. Records token/cost/failure accounting into `subagent_invocations`
 *      (`harness = "antigravity"`).
 *   4. Best-effort deletes ephemeral child conversations via local
 *      `ConversationService/DeleteConversation` when `ANTIGRAVITY_LS_ADDRESS`
 *      and `ANTIGRAVITY_CSRF_TOKEN` are available so hidden runs never clutter
 *      the user's conversation list.
 */

import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { recordSubagentInvocation } from "@magic-context/core/features/magic-context/storage-subagent-invocations";
import { sessionLog } from "@magic-context/core/shared/logger";
import type { ModelInput, ResolvedModelEntry } from "@magic-context/core/shared/model-resolution";
import type { Database } from "@magic-context/core/shared/sqlite";
import type {
	SubagentRunner,
	SubagentRunOptions,
	SubagentRunResult,
} from "@magic-context/core/shared/subagent-runner";

export interface AgyPrintJsonOutput {
	conversation_id?: string;
	status?: string;
	response?: string;
	error?: string;
	duration_seconds?: number;
	num_turns?: number;
	finished_reason?: string;
	usage?: {
		input_tokens?: number;
		output_tokens?: number;
		thinking_tokens?: number;
		cache_read_tokens?: number;
		total_tokens?: number;
	};
}

export function detectAgyBinary(): string | null {
	const candidates = [
		process.env.AGY_BIN?.trim(),
		join(homedir(), ".local", "bin", "agy"),
		"/usr/local/bin/agy",
		"/opt/homebrew/bin/agy",
	].filter((p): p is string => Boolean(p));

	for (const candidate of candidates) {
		if (existsSync(candidate)) return candidate;
	}
	return "agy";
}

function normalizeAttempt(input: ModelInput): ResolvedModelEntry {
	return typeof input === "string" ? { model: input } : input;
}

export function parseAgyJsonOutput(stdout: string): AgyPrintJsonOutput | null {
	const lines = stdout
		.split(/\r?\n/)
		.map((l) => l.trim())
		.filter((l) => l.startsWith("{") && l.endsWith("}"));
	for (let i = lines.length - 1; i >= 0; i--) {
		try {
			const parsed = JSON.parse(lines[i] ?? "") as AgyPrintJsonOutput;
			if (typeof parsed === "object" && parsed !== null) {
				return parsed;
			}
		} catch {
			// continue scanning earlier lines
		}
	}
	return null;
}

async function deleteEphemeralConversation(conversationId?: string): Promise<void> {
	if (!conversationId) return;
	const address = process.env.ANTIGRAVITY_LS_ADDRESS?.trim();
	const token = process.env.ANTIGRAVITY_CSRF_TOKEN?.trim();
	if (!address || !token) return;
	try {
		await fetch(`http://${address}/product.v1.ConversationService/DeleteConversation`, {
			method: "POST",
			headers: {
				"Content-Type": "application/json",
				"Connect-Protocol-Version": "1",
				"x-antigravity-csrf-token": token,
			},
			body: JSON.stringify({ conversationId }),
			signal: AbortSignal.timeout(3_000),
		});
	} catch {
		// Best-effort cleanup only.
	}
}

export class AntigravitySubagentRunner implements SubagentRunner {
	readonly harness = "antigravity";
	private readonly agyBin: string;
	private readonly db?: Database;

	constructor(options: { agyBin?: string; db?: Database } = {}) {
		this.agyBin = options.agyBin ?? detectAgyBinary() ?? "agy";
		this.db = options.db;
	}

	async run(options: SubagentRunOptions): Promise<SubagentRunResult> {
		const attempts: ResolvedModelEntry[] = [];
		if (options.model) {
			attempts.push({
				model: options.model,
				qualifier: options.thinkingLevel,
				sourceConfigKey: options.accountingModelConfigKey,
			});
		}
		for (const fb of options.fallbackModels ?? []) {
			attempts.push(normalizeAttempt(fb));
		}
		if (attempts.length === 0) {
			return {
				ok: false,
				reason: "invalid_prompt",
				error: "No Antigravity model configured for subagent run.",
				durationMs: 0,
			};
		}

		let lastFailure: SubagentRunResult = {
			ok: false,
			reason: "model_failed",
			error: "All configured models failed.",
			durationMs: 0,
		};

		for (const attempt of attempts) {
			if (options.signal?.aborted) {
				return {
					ok: false,
					reason: "abort",
					error: "Aborted before attempt",
					durationMs: 0,
				};
			}
			const result = await this.runSingleAttempt(options, attempt);
			if (result.ok) return result;
			lastFailure = result;
			if (result.reason === "abort") return result;
		}

		return lastFailure;
	}

	private async runSingleAttempt(
		options: SubagentRunOptions,
		attempt: ResolvedModelEntry,
	): Promise<SubagentRunResult> {
		const startedAt = Date.now();
		const timeoutMs = Math.max(15_000, options.timeoutMs ?? 180_000);
		const timeoutSecs = Math.ceil(timeoutMs / 1_000);

		const combinedPrompt = [
			"<system_instructions>",
			options.systemPrompt.trim(),
			"</system_instructions>",
			"",
			options.userMessage,
		].join("\n");

		const args: string[] = [
			"--model",
			attempt.model,
			"--output-format",
			"json",
			"--disable-slash-commands",
			"--print-timeout",
			`${timeoutSecs}s`,
		];
		if (attempt.qualifier) {
			args.push("--effort", attempt.qualifier);
		}
		args.push(`-p=${combinedPrompt}`);

		return new Promise<SubagentRunResult>((resolvePromise) => {
			const child = spawn(this.agyBin, args, {
				cwd: options.cwd ?? process.cwd(),
				env: {
					...process.env,
					MAGIC_CONTEXT_SUBAGENT: "1",
				},
				stdio: ["ignore", "pipe", "pipe"],
			});

			let stdout = "";
			let stderr = "";
			let settled = false;
			let timedOut = false;

			const finish = (result: SubagentRunResult, parsed?: AgyPrintJsonOutput | null) => {
				if (settled) return;
				settled = true;
				clearTimeout(killTimer);
				if (options.signal) options.signal.removeEventListener("abort", onAbort);

				if (this.db && options.accountingSessionId && options.accountingSubagent) {
					try {
						const endedAt = Date.now();
						const slashIdx = attempt.model.indexOf("/");
						const providerId = slashIdx > 0 ? attempt.model.slice(0, slashIdx) : "antigravity";
						const modelId = slashIdx > 0 ? attempt.model.slice(slashIdx + 1) : attempt.model;
						recordSubagentInvocation(this.db, {
							sessionId: options.accountingSessionId,
							harness: "antigravity",
							subagent: options.accountingSubagent,
							task: options.accountingTask ?? null,
							providerId,
							modelId,
							status: result.ok
								? "completed"
								: result.reason === "timeout"
									? "timed_out"
									: result.reason === "abort"
										? "aborted"
										: result.reason === "no_assistant"
											? "empty"
											: "failed",
							inputTokens: parsed?.usage?.input_tokens ?? 0,
							outputTokens: parsed?.usage?.output_tokens ?? 0,
							cacheReadTokens: parsed?.usage?.cache_read_tokens ?? 0,
							cacheWriteTokens: 0,
							startedAt,
							endedAt,
							error: result.ok ? null : result.error,
							parentInvocationId: options.accountingParentInvocationId ?? null,
						});
					} catch {
						// Accounting must never fail a completed subagent run.
					}
				}

				if (parsed?.conversation_id) {
					void deleteEphemeralConversation(parsed.conversation_id);
				}

				resolvePromise(result);
			};

			const onAbort = () => {
				try {
					child.kill("SIGTERM");
				} catch {
					// ignore
				}
				finish({
					ok: false,
					reason: "abort",
					error: "Aborted by caller",
					durationMs: Date.now() - startedAt,
				});
			};

			if (options.signal) {
				options.signal.addEventListener("abort", onAbort, { once: true });
			}

			const killTimer = setTimeout(() => {
				timedOut = true;
				try {
					child.kill("SIGTERM");
					setTimeout(() => {
						try {
							child.kill("SIGKILL");
						} catch {
							// ignore
						}
					}, 3_000).unref();
				} catch {
					// ignore
				}
			}, timeoutMs + 5_000);

			child.stdout.on("data", (chunk: Buffer) => {
				stdout += chunk.toString("utf8");
			});
			child.stderr.on("data", (chunk: Buffer) => {
				stderr += chunk.toString("utf8");
			});

			child.on("error", (err) => {
				sessionLog(
					options.accountingSessionId ?? "antigravity",
					`agy subagent spawn error model=${attempt.model}: ${err.message}`,
				);
				finish({
					ok: false,
					reason: "spawn_failed",
					error: `Failed to spawn agy: ${err.message}`,
					durationMs: Date.now() - startedAt,
				});
			});

			child.on("close", (code) => {
				const durationMs = Date.now() - startedAt;
				const parsed = parseAgyJsonOutput(stdout);
				if (timedOut || parsed?.finished_reason === "print_timeout") {
					finish(
						{
							ok: false,
							reason: "timeout",
							error: parsed?.error ?? `agy timed out after ${timeoutSecs}s`,
							durationMs,
						},
						parsed,
					);
					return;
				}
				const text = (parsed?.response ?? "").trim();
				if (code === 0 && parsed?.status !== "ERROR" && text.length > 0) {
					finish(
						{
							ok: true,
							assistantText: text,
							durationMs,
							meta: { model: attempt.model, conversationId: parsed?.conversation_id },
						},
						parsed,
					);
					return;
				}
				if (code === 0 && parsed?.status !== "ERROR" && text.length === 0) {
					finish(
						{
							ok: false,
							reason: "no_assistant",
							error: "Antigravity subagent returned empty response",
							durationMs,
						},
						parsed,
					);
					return;
				}
				const errMsg =
					parsed?.error ?? (stderr.trim() || `agy exited with code ${code ?? "unknown"}`);
				finish(
					{
						ok: false,
						reason: "non_zero_exit",
						error: errMsg,
						durationMs,
					},
					parsed,
				);
			});
		});
	}
}
