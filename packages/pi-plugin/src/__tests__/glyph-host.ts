import { createRequire } from "node:module";
import { preparePiDispatch } from "../pi-dispatch-structure";
import {
	CUSTOM_HOST_APIS,
	type CustomHostApi,
	type CustomHostModel,
	customHostModel,
	loadCustomHost,
} from "./omp-custom-host";
import { pinOmpLoggerFiles } from "./omp-log-files";

/*
 * Requests as Oh My Pi builds them for a model whose icons it rewrites. The
 * prepared messages go through the published coding agent's conversion, then
 * through the published `streamSimple`, which runs the host's own
 * applyGlyphCodec and hands the result to the provider's converter. The request
 * stops in the payload hook; nothing is sent.
 */

const require = createRequire(import.meta.url);
const packageRoot = (alias: string) =>
	require.resolve(`${alias}/package.json`).slice(0, -12);

await pinOmpLoggerFiles(String(process.env.HOME), [
	"omp-pi-ai-171",
	"omp-pi-ai-1812",
	"omp-pi-ai-18222",
	"omp-pi-ai-1986",
	"omp-pi-ai-19814",
	"omp-coding-agent-18220",
]);

type Message = Record<string, unknown>;
// biome-ignore lint/suspicious/noExplicitAny: foreign wire shape
type Body = any;

export interface GlyphRequest {
	system?: string[];
	tools?: {
		name: string;
		description: string;
		parameters: unknown;
		editPayload?: boolean;
	}[];
	/** What the host still adds to the converted messages: its date reminder. */
	remind?: (context: Body) => Body;
	/** A provider session that has just begun, as after a restart. */
	restarted?: true;
}

const read = (description: string) => ({
	name: "read",
	description,
	parameters: { type: "object", properties: {} },
});
export const PLAIN_REQUEST: Required<
	Omit<GlyphRequest, "remind" | "restarted">
> = {
	system: ["You are a coding agent.", "Rules."],
	tools: [read("Reads a file."), { ...read("Writes."), name: "write" }],
};
export const toolsWith = (description: string) => [
	...PLAIN_REQUEST.tools.slice(0, 1),
	{ ...read(description), name: "write" },
];

/** A Claude model as the host's catalogue marks it. */
export const glyphModel = (
	api: CustomHostApi,
	overrides: Record<string, unknown> = {},
) =>
	customHostModel(api, {
		identity: { class: "anthropic" },
		requiresGlyphTokenization: true,
		...overrides,
	}) as CustomHostModel & { requiresGlyphTokenization: boolean };

const load = async (version: string, agent: string, ai: string) => {
	const agentRoot = packageRoot(agent);
	const aiRoot = packageRoot(ai);
	if (require(`${aiRoot}package.json`).version !== version)
		throw new Error(`${ai} is not ${version}`);
	const host = await loadCustomHost(version, agentRoot, aiRoot);
	const { streamSimple } = await import(`${aiRoot}src/stream.ts`);
	const { registerCustomApi } = await import(`${aiRoot}src/api-registry.ts`);
	const chat = await import(`${aiRoot}src/providers/openai-completions.ts`);
	// An extension's own API that hands its requests to the host's Chat streamer.
	registerCustomApi("extension-api", chat.streamOpenAICompletions);
	/** What the host puts into the texts of a request to break tags, from 19.8.2. */
	const markup: Body = await import(
		`${aiRoot}src/utils/tool-markup-defuse.ts`
	).catch(() => undefined);
	const { getDialectDefinition } = await import(
		`${aiRoot}src/dialect/factory.ts`
	);
	const { filterProviderReplayMessages } = await import(
		Bun.resolveSync("@oh-my-pi/pi-agent-core", agentRoot)
	);
	/** The request for `messages`, which are what the context hook returned. */
	const request = async (
		messages: readonly Message[],
		model: CustomHostModel,
		{
			system,
			tools,
			remind = (context) => context,
			restarted,
		}: GlyphRequest = {},
	): Promise<Body> => {
		const converted = filterProviderReplayMessages(
			host.convert(messages, model),
		);
		const controller = new AbortController();
		let payload: Body;
		let reply: Body;
		try {
			reply = await streamSimple(
				model,
				remind({
					systemPrompt: system ?? PLAIN_REQUEST.system,
					tools: tools ?? PLAIN_REQUEST.tools,
					messages: converted,
				}),
				{
					apiKey: "ksk_fixture_not_a_key",
					region: "us-east-1",
					cacheRetention: "none",
					...(restarted ? { providerSessionState: new Map() } : {}),
					signal: controller.signal,
					fetch: () => {
						throw new Error("network forbidden in converter test");
					},
					onPayload: (value: unknown) => {
						// A Google request also holds the abort signal, which has no copy.
						payload = JSON.parse(JSON.stringify(value));
						controller.abort();
						throw new Error("stopped after request construction");
					},
				},
			).result();
		} catch (error) {
			if (!payload) throw error;
		}
		if (!payload)
			throw new Error(`no payload was built: ${reply?.errorMessage}`);
		return payload;
	};
	return {
		version,
		markup,
		dialect: getDialectDefinition as (name: string) => Body,
		delta: host.delta,
		reminders: host.reminders,
		request,
		/** The APIs `request` can build a request for in this version. */
		apis: CUSTOM_HOST_APIS.filter(
			(api) => api !== "google-gemini-cli" && host.supports(api),
		),
	};
};
export type GlyphHost = Awaited<ReturnType<typeof load>>;

export const glyphHosts = [
	await load("18.12.3", "omp-coding-agent-1812", "omp-pi-ai-1812"),
	await load("18.18.6", "omp-coding-agent-18186", "omp-pi-ai-18186"),
	await load("18.22.2", "omp-coding-agent-18220", "omp-pi-ai-18222"),
	await load("19.8.6", "omp-coding-agent-1988", "omp-pi-ai-1986"),
	await load("19.8.8", "omp-coding-agent-1988", "omp-pi-ai-1988"),
	await load("19.8.14", "omp-coding-agent-1988", "omp-pi-ai-19814"),
];

/** The last release without the rewriting this repository installs. */
export const hostBeforeGlyphs = () =>
	load("17.1.7", "omp-coding-agent-1812", "omp-pi-ai-171");

export const preparedFor = (
	messages: readonly Message[],
	model: CustomHostModel,
	version: string,
) =>
	preparePiDispatch(
		structuredClone(messages) as Message[],
		model as never,
		true,
		undefined,
		version,
	).structure;
