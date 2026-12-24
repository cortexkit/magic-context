import { createHash } from "node:crypto";
import { mkdirSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import { pinOmpLoggerFiles } from "./omp-log-files";

/*
 * Oh My Pi's own conversion of custom messages (pi-coding-agent
 * session/messages.ts) and its provider serializers, for the three versions the
 * custom-message tests compare the plugin's prediction with. Every step runs the
 * published code with a throwaway HOME; nothing is sent.
 *
 * The installed packages are of a neighbouring release. For 18.18.8, 18.18.9
 * and 19.8.10 the published session/messages.ts is byte-identical to the
 * installed one, which the digest of the published file proves on every run.
 */

const { dir: root, cleanup } = createTestTempDir("mc-omp-custom-host-");
const saved = new Map<string, string | undefined>();
for (const key of [
	"HOME",
	"XDG_CONFIG_HOME",
	"XDG_DATA_HOME",
	"XDG_CACHE_HOME",
	"XDG_STATE_HOME",
	"XDG_RUNTIME_DIR",
	"PI_CODING_AGENT_DIR",
	"OMP_CODING_AGENT_DIR",
	"MAGIC_CONTEXT_STORAGE_DIR",
]) {
	saved.set(key, process.env[key]);
	process.env[key] = join(root, key);
	mkdirSync(join(root, key), { recursive: true });
}
export function restoreOmpCustomHostEnvironment(): void {
	for (const [key, value] of saved) {
		if (value === undefined) delete process.env[key];
		else process.env[key] = value;
	}
	cleanup();
}

const definitions = [
	{
		version: "18.18.8",
		alias: "18186",
		messages:
			"d5bbb9e02fa165232b9aa38718c977fb357f6d4d88544406daf5ddc0cde1a684",
	},
	{
		version: "18.18.9",
		alias: "18190",
		messages:
			"2b74a84bfd3bd654ce6fe8846ac8d6fbb8cf5fa25a84c8100c8e9db30ceabb6d",
	},
	{
		version: "19.8.10",
		alias: "1988",
		messages:
			"e0c352e0bcc1ad2ae68f92c3ed75b2205f8606d5814b9db814722c2e590ccaa2",
	},
] as const;

const require = createRequire(import.meta.url);
const packageRoot = (alias: string) =>
	require.resolve(`${alias}/package.json`).slice(0, -12);
await pinOmpLoggerFiles(root, [
	...definitions.flatMap(({ alias }) => [
		`omp-coding-agent-${alias}`,
		`omp-pi-ai-${alias}`,
	]),
	"omp-coding-agent-1812",
	"omp-pi-ai-1811",
]);

type Message = Record<string, unknown>;
// biome-ignore lint/suspicious/noExplicitAny: foreign wire shape
type Body = any;

export const CUSTOM_HOST_APIS = [
	"anthropic-messages",
	"openai-completions",
	"openai-responses",
	"azure-openai-responses",
	"openai-codex-responses",
	"google-generative-ai",
	"google-vertex",
	"google-gemini-cli",
	"bedrock-converse-stream",
	"ollama-chat",
	"kiro-api",
] as const;
export type CustomHostApi = (typeof CUSTOM_HOST_APIS)[number];

const classOf = (api: string) =>
	api === "anthropic-messages" ||
	api === "bedrock-converse-stream" ||
	api === "kiro-api"
		? "anthropic"
		: api.startsWith("google")
			? "gemini"
			: "gpt";
const providers: Partial<Record<string, string>> = {
	"anthropic-messages": "anthropic",
	"openai-codex-responses": "openai-codex",
	"bedrock-converse-stream": "amazon-bedrock",
	"ollama-chat": "ollama",
	"kiro-api": "kiro",
};
const ids = {
	anthropic: "claude-opus-4-8",
	gemini: "gemini-3-pro",
	gpt: "gpt-5",
};

/** A receiving model of `api`, with every compat switch the converters read. */
export function customHostModel(
	api: CustomHostApi | "openrouter" | "extension-api",
	overrides: Record<string, unknown> = {},
) {
	const family = classOf(api);
	return {
		api,
		provider:
			providers[api] ?? (api.startsWith("google") ? "google" : "openai"),
		id: ids[family],
		name: "Fixture model",
		baseUrl: "http://127.0.0.1:1/v1",
		input: ["text", "image"],
		identity: { class: family },
		reasoning: false,
		contextWindow: 128_000,
		maxTokens: 100,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
		compat: {
			supportsDeveloperRole: true,
			supportsImageDetailOriginal: false,
			supportsMidConversationSystem: true,
			promptCacheMode: "none",
		},
		...overrides,
	};
}
export type CustomHostModel = ReturnType<typeof customHostModel>;

/**
 * The payload of a provider that exposes its encoder only through its stream.
 * The request stops in the payload hook, before any transport.
 */
async function capture(
	stream: Body,
	model: CustomHostModel,
	context: Body,
): Promise<Body> {
	const controller = new AbortController();
	let payload: Body;
	let fetches = 0;
	const reply = await stream(model, context, {
		apiKey: "ksk_fixture_not_a_key",
		region: "us-east-1",
		cacheRetention: "none",
		signal: controller.signal,
		fetch: () => {
			fetches++;
			throw new Error("network forbidden in converter test");
		},
		onPayload: (value: unknown) => {
			payload = structuredClone(value);
			controller.abort();
			throw new Error("stopped after request construction");
		},
	}).result();
	if (fetches) throw new Error("the converter test reached the network");
	if (!payload) throw new Error(`no payload was built: ${reply?.errorMessage}`);
	return payload;
}

/**
 * The conversion and the serializers of the packages at `agent` and `aiRoot`,
 * both ending in a slash. `digest` is the published session/messages.ts.
 */
export const loadCustomHost = async (
	version: string,
	agent: string,
	aiRoot: string,
	digest?: string,
) => {
	const ai = `${aiRoot}src/providers/`;
	const found = createHash("sha256")
		.update(readFileSync(`${agent}src/session/messages.ts`))
		.digest("hex");
	if (digest && found !== digest)
		throw new Error(`the installed conversion is not the one of ${version}`);
	const provider = (file: string) => import(`${ai}${file}.ts`);
	const optional = (file: string) => provider(file).catch(() => undefined);
	const messages = await import(`${agent}src/session/messages.ts`);
	const [anthropic, chat, responses, shared, codex, google] = await Promise.all(
		[
			provider("anthropic"),
			provider("openai-completions"),
			provider("openai-responses"),
			provider("openai-shared"),
			provider("openai-codex-responses"),
			provider("google-shared"),
		],
	);
	const bedrock = await provider("amazon-bedrock");
	const ollama = await provider("ollama");
	// 19.x has no Gemini CLI provider; Kiro exists from 18.22.2 on.
	const geminiCli = await optional("google-gemini-cli");
	const kiro = await optional("kiro/stream");
	const reminders = await import(`${agent}src/session/date-cwd-reminder.ts`);

	/** What the host hands the provider for `prepared`, the context hook's result. */
	const convert = (
		prepared: readonly Message[],
		model: CustomHostModel,
	): Message[] =>
		messages.convertToLlm(
			// sdk.ts transformContext wraps before convertToLlm.
			messages.wrapSteeringForModel(structuredClone(prepared)),
			model,
		);
	const encode = async (
		converted: readonly Message[],
		model: CustomHostModel,
	): Promise<Body> => {
		const context = {
			systemPrompt: ["base instructions", "more instructions"],
			messages: converted,
			tools: [],
		};
		switch (model.api) {
			case "anthropic-messages":
				return {
					system: [{ type: "text", text: "base instructions" }],
					max_tokens: 100,
					messages: anthropic.convertAnthropicMessages(converted, model, false),
				};
			case "openai-completions":
			case "openrouter":
				return {
					messages: chat.convertMessages(model, context, model.compat),
				};
			case "openai-responses":
				return responses.buildParams(model, context, undefined, undefined)
					.params;
			case "azure-openai-responses":
				// The options of azure-openai-responses.ts buildParams.
				return {
					input: shared.buildResponsesInput({
						model,
						context,
						strictResponsesPairing: true,
						supportsImageDetailOriginal: false,
						systemRole: "system",
						nativeHistory: { replay: true, filterReasoning: false },
						includeThinkingSignatures: true,
						developerStringContent: true,
						preserveAssistantMessageIds: true,
						repairOrphanOutputs: true,
					}),
				};
			case "openai-codex-responses":
				return codex.buildTransformedCodexRequestBody(
					model,
					context,
					undefined,
					"fixture-cache",
				);
			case "google-generative-ai":
			case "google-vertex":
				return google.buildGoogleGenerateContentParams(model, context, {});
			case "google-gemini-cli":
				return geminiCli.buildRequest(model, context, "project", {});
			case "bedrock-converse-stream":
				return capture(bedrock.streamBedrock, model, context);
			case "ollama-chat":
				return capture(ollama.streamOllama, model, context);
			case "kiro-api":
				return capture(kiro.streamKiro, model, context);
			default:
				// An extension's own API, handed on to the host's Chat streamer.
				return capture(chat.streamOpenAICompletions, model, context);
		}
	};
	return {
		version,
		agent,
		supports: (api: CustomHostApi) =>
			(api !== "google-gemini-cli" || !!geminiCli) &&
			(api !== "kiro-api" || !!kiro),
		convert,
		encode,
		/** The items a request has behind `previous` and its response, or null. */
		delta: shared.buildResponsesDeltaInput as (
			previous: Body,
			responseItems: readonly unknown[],
			current: Body,
		) => unknown[] | null,
		/** What puts the date reminder into a converted history. */
		reminders: () =>
			new reminders.DateCwdReminderInjector() as {
				transform(context: Body, date: string, cwd: string): Body;
			},
		/** The provider request for `prepared`. */
		send: (prepared: readonly Message[], model: CustomHostModel) =>
			encode(convert(prepared, model), model),
		/** The items a Responses converter makes of `converted` alone. */
		items: (converted: readonly Message[], model: CustomHostModel): Body[] =>
			model.api === "openai-codex-responses"
				? codex.convertCodexResponsesMessages(model, { messages: converted })
				: shared.buildResponsesInput({
						model,
						context: { messages: converted },
						strictResponsesPairing: false,
						supportsImageDetailOriginal: false,
						nativeHistory: { replay: true, filterReasoning: false },
					}),
	};
};
export type CustomHost = Awaited<ReturnType<typeof loadCustomHost>>;

export const customHosts = await Promise.all(
	definitions.map(({ version, alias, messages }) =>
		loadCustomHost(
			version,
			packageRoot(`omp-coding-agent-${alias}`),
			packageRoot(`omp-pi-ai-${alias}`),
			messages,
		),
	),
);

/**
 * The converters of 18.11.3, for the rules 18.12.3 changed. Its
 * google-shared.ts is byte-identical in every release up to 18.12.2. No coding
 * agent of that release is installed, so the one of 18.12.3 prepares the
 * messages; use it only for prompts, answers and tool results, which that step
 * hands on as they are.
 */
export const loadHostBeforeCallOrder = () =>
	loadCustomHost(
		"18.11.3",
		packageRoot("omp-coding-agent-1812"),
		packageRoot("omp-pi-ai-1811"),
	);
