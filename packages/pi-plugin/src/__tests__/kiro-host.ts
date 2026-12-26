import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import { registerPiGuardedContext } from "../pi-context-refusal";
import { __setPiHarnessKindForTesting } from "../pi-harness-kind";
import { fakeContext } from "../test-utils.test";
import { observePiComparison } from "./dispatch-comparison-probe";
import { pinOmpLoggerFiles } from "./omp-log-files";

/*
 * Runs Oh My Pi's published Kiro provider up to the network, with the plugin's
 * dispatch check on its payload hook. The steps between the context hook and
 * the provider are the published coding agent's own, in its order (sdk.ts
 * transformContext, convertToLlmFinal, createTransformProviderContext).
 */

const parent = join(tmpdir(), "magic-context", "kiro");
mkdirSync(parent, { recursive: true });
const root = createTestTempDirFromPath(join(parent, "host-"));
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
export function restoreKiroHostEnvironment(): void {
	__setPiHarnessKindForTesting(undefined);
	for (const [key, value] of saved) {
		if (value === undefined) delete process.env[key];
		else process.env[key] = value;
	}
}

const require = createRequire(import.meta.url);
const packageRoot = (alias: string) =>
	require.resolve(`${alias}/package.json`).slice(0, -12);
const AGENT = "omp-coding-agent-1988";
const providers = [
	{ version: "18.22.2", alias: "omp-pi-ai-18222" },
	{ version: "19.8.6", alias: "omp-pi-ai-1986" },
	{ version: "19.8.8", alias: "omp-pi-ai-1988" },
	{ version: "19.8.14", alias: "omp-pi-ai-19814" },
] as const;
await pinOmpLoggerFiles(root, [AGENT, ...providers.map(({ alias }) => alias)]);

const agentRoot = packageRoot(AGENT);
const { ExtensionRunner } = await import(
	`${agentRoot}src/extensibility/extensions/runner.ts`
);
const { convertToLlm, wrapSteeringForModel } = await import(
	`${agentRoot}src/session/messages.ts`
);
const { DateCwdReminderInjector } = await import(
	`${agentRoot}src/session/date-cwd-reminder.ts`
);
const { SecretObfuscator } = await import(
	`${agentRoot}src/secrets/obfuscator.ts`
);
const { obfuscateMessages } = await import(
	`${agentRoot}src/secrets/message-transform.ts`
);
const { filterProviderReplayMessages } = await import(
	Bun.resolveSync("@oh-my-pi/pi-agent-core", agentRoot)
);

export const kiroHosts = await Promise.all(
	providers.map(async ({ version, alias }) => {
		const path = packageRoot(alias);
		if (require(`${path}package.json`).version !== version)
			throw new Error(`${alias} is not ${version}`);
		return {
			version,
			streamKiro: (await import(`${path}src/providers/kiro/stream.ts`))
				.streamKiro,
			/** The host's own way to the provider, with everything it changes there. */
			streamSimple: (await import(`${path}src/stream.ts`)).streamSimple,
			withCredentialRedaction: (
				await import(`${path}src/providers/transform-messages.ts`)
			).withCredentialRedaction as
				| (<T>(enabled: boolean, run: () => T) => T)
				| undefined,
		};
	}),
);
export type KiroHost = (typeof kiroHosts)[number];

export const kiroModel = {
	api: "kiro-api",
	provider: "kiro",
	id: "claude-sonnet-4.5",
	name: "Claude Sonnet 4.5",
	baseUrl: "https://provider.invalid/",
	input: ["text", "image"],
	reasoning: false,
	contextWindow: 200_000,
	maxTokens: 8_192,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
};

type Message = Record<string, unknown>;
export interface KiroPayload {
	// The converter's own types are not exported; tests change these at will.
	conversationState: {
		conversationId: string;
		// biome-ignore lint/suspicious/noExplicitAny: foreign wire shape
		currentMessage: { userInputMessage: any };
		// biome-ignore lint/suspicious/noExplicitAny: foreign wire shape
		history?: any[];
	};
	[key: string]: unknown;
}
interface SendOptions {
	system?: string[];
	tools?: unknown[];
	secrets?: { content: string; mode?: string; replacement?: string }[];
	credentialRedaction?: boolean;
	/** Changes to the messages after the context hook, before conversion. */
	messages?: (messages: Message[]) => Message[];
	/** Changes to the converted messages, before the provider. */
	converted?: (messages: Message[]) => Message[];
	/** Changes to the payload between the converter and the check. */
	payload?: (payload: KiroPayload) => void;
}

/** Run `register` where the plugin finds this version of Oh My Pi running. */
export function asOmp(version: string, register: () => void): void {
	__setPiHarnessKindForTesting("omp");
	const entry = join(root, `omp-${version}`);
	mkdirSync(entry, { recursive: true });
	writeFileSync(join(entry, "omp.js"), "// The running Oh My Pi entrypoint.");
	writeFileSync(
		join(entry, "package.json"),
		JSON.stringify({ name: "@oh-my-pi/pi-coding-agent", version }),
	);
	const argv1 = process.argv[1];
	process.argv[1] = join(entry, "omp.js");
	try {
		register();
	} finally {
		process.argv[1] = argv1;
		rmSync(entry, { recursive: true, force: true });
	}
}

/** One session of the plugin's dispatch check inside a published host. */
export function kiroSession(
	host: KiroHost,
	model: Record<string, unknown> = kiroModel,
) {
	const notices: string[] = [];
	const handlers = new Map<string, unknown[]>();
	const errors: unknown[] = [];
	const session = `kiro-${host.version}-${crypto.randomUUID()}`;
	const ctx = {
		...fakeContext(session),
		cwd: root,
		model,
		abort: () => {},
		ui: { notify: (message: string) => notices.push(message) },
	};
	let prepared: Message[] = [];
	let difference: ReturnType<typeof observePiComparison>["difference"];
	asOmp(host.version, () =>
		registerPiGuardedContext(
			{
				on: (name: string, handler: (...args: unknown[]) => unknown) =>
					handlers.set(name, [
						name === "before_provider_request"
							? (...args: unknown[]) => {
									const observed = observePiComparison(() => handler(...args));
									difference = observed.difference;
									return observed.result;
								}
							: handler,
					]),
				appendEntry: () => {},
			} as never,
			async () => ({ messages: structuredClone(prepared) }) as never,
		),
	);
	const runner = new ExtensionRunner(
		[{ path: "magic-context", handlers }],
		{},
		root,
		{},
		{},
	);
	runner.createContext = () => ctx;
	runner.onError((error: unknown) => errors.push(error));
	const reminder = new DateCwdReminderInjector();
	let returned: Message[] = [];

	return {
		notices,
		errors,
		/** Run the context hook with `messages` as what this plugin returns. */
		async pass(messages: Message[]) {
			prepared = messages;
			returned = await runner.emitContext([
				{ role: "user", content: "raw", timestamp: 1 },
			]);
		},
		/** Send what the last pass returned; resolves to the captured payload. */
		async send(options: SendOptions = {}) {
			const obfuscator = options.secrets
				? new SecretObfuscator(
						options.secrets.map((entry) => ({ type: "plain", ...entry })),
						"fixture-key",
					)
				: undefined;
			const system = options.system ?? ["You are a coding agent.", "Rules."];
			let messages = structuredClone(returned);
			if (options.messages) messages = options.messages(messages);
			messages = filterProviderReplayMessages(
				convertToLlm(wrapSteeringForModel(messages), model, obfuscator),
			);
			if (obfuscator) messages = obfuscateMessages(obfuscator, messages);
			const context = reminder.transform(
				{ messages, systemPrompt: system, tools: options.tools },
				"2026-02-03",
				root,
			);
			if (options.converted)
				context.messages = options.converted([...context.messages]);
			let captured: KiroPayload | undefined;
			let bodies = 0;
			const run = () =>
				// Only this way runs the host's rewriting of icons.
				(model.requiresGlyphTokenization ? host.streamSimple : host.streamKiro)(
					model,
					context,
					{
						apiKey: "ksk_fixture_not_a_key",
						onPayload: async (payload: KiroPayload) => {
							options.payload?.(payload);
							captured = structuredClone(payload);
							const before = JSON.stringify(payload);
							const result = await runner.emitBeforeProviderRequest(
								payload,
								model,
							);
							// The check reads the request and must not touch it.
							if (JSON.stringify(payload) !== before)
								throw new Error("the payload was changed");
							if (result !== payload && notices.length === 0)
								throw new Error("the payload was replaced without a refusal");
							return result;
						},
						fetch: async (_url: string, init: { body: string }) => {
							bodies++;
							if (init.body !== JSON.stringify(captured))
								throw new Error("another body was sent");
							throw new Error("stopped before the network");
						},
					},
				);
			const stream =
				options.credentialRedaction && host.withCredentialRedaction
					? host.withCredentialRedaction(true, run)
					: run();
			const reply = await stream.result();
			if (!captured)
				throw new Error(`the converter made no payload: ${reply.errorMessage}`);
			if (errors.length) throw new Error(JSON.stringify(errors));
			return { payload: captured, sent: bodies === 1, difference };
		},
	};
}
