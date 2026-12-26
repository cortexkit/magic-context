import { registerPiGuardedContext } from "../pi-context-refusal";
import { fakeContext } from "../test-utils.test";
import { observePiComparison } from "./dispatch-comparison-probe";
import { asOmp } from "./kiro-host";

// biome-ignore lint/suspicious/noExplicitAny: foreign wire shape
type Body = any;
type Message = Record<string, unknown>;

/**
 * The plugin's request check in one session of Oh My Pi `version`, called with
 * finished requests. `entries` are the messages the session has saved.
 */
export function guardedRequests(
	version: string,
	model: Record<string, unknown>,
	entries: Message[] = [],
	cwd?: string,
) {
	type Handler = (event: unknown, ctx: unknown) => unknown;
	const handlers = new Map<string, Handler>();
	const refusals: string[] = [];
	let difference: ReturnType<typeof observePiComparison>["difference"];
	let prepared: Message[] = [];
	const base = fakeContext(crypto.randomUUID(), cwd);
	const ctx = {
		...base,
		model,
		abort: () => {},
		sessionManager: {
			...base.sessionManager,
			getEntries: () =>
				entries.map((message, index) => ({
					type: "message",
					id: `entry-${index}`,
					message,
				})),
		},
	};
	asOmp(version, () =>
		registerPiGuardedContext(
			{
				on: (name: string, handler: Handler) => handlers.set(name, handler),
				appendEntry: (_type: string, data: { message: string }) =>
					refusals.push(data.message),
			} as never,
			async () => ({ messages: prepared }) as never,
		),
	);
	const dispatch = (payload: Body): Body => {
		const observed = observePiComparison(() =>
			handlers.get("before_provider_request")?.({ payload }, ctx),
		);
		difference = observed.difference;
		return observed.result;
	};
	return {
		refusals,
		get difference() {
			return difference?.detail;
		},
		/** One context pass; what it returns is what the host goes on with. */
		async pass(messages: Message[]): Promise<Message[]> {
			prepared = messages;
			const result = (await handlers.get("context")?.(
				{ messages: entries.slice() },
				ctx,
			)) as { messages: Message[] };
			return result.messages;
		},
		/** The session goes on in another folder. */
		move(folder: string) {
			ctx.cwd = folder;
		},
		/** What the hook returns in place of the request. */
		dispatch,
		/** The model's finished answer, as Oh My Pi reports it before the next request. */
		async answered(message: Message) {
			await handlers.get("assistant_message")?.({ message }, ctx);
		},
		/** The reason the request was refused for, or undefined when it may be sent. */
		send(payload: Body): string | undefined {
			const before = refusals.length;
			const replaced = dispatch(payload);
			return replaced === undefined
				? undefined
				: (refusals[before] ?? "refused");
		},
	};
}
