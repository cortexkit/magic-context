import { describe, expect, it } from "bun:test";

import {
	CTX_STATUS_CUSTOM_TYPE,
	type CtxStatusEntryData,
	type PiMessageSender,
	registerCtxStatusEntryRenderer,
	sendCtxStatusMessage,
	shouldShowCtxStatusDialog,
	showCtxStatusDialog,
} from "./pi-command-utils";

describe("ctx-status entries", () => {
	it("appends model-invisible entry data instead of sending a message", () => {
		const appended: Array<{ customType: string; data: unknown }> = [];
		let sent = 0;
		const pi = {
			registerEntryRenderer() {},
			appendEntry(customType: string, data?: unknown) {
				appended.push({ customType, data });
			},
			sendMessage() {
				sent += 1;
			},
		} as unknown as PiMessageSender;

		registerCtxStatusEntryRenderer(pi);
		sendCtxStatusMessage(
			pi,
			{ title: "Magic Embed", text: "Embedding history…", level: "info" },
			{ completed: 2 },
		);

		expect(appended).toEqual([
			{
				customType: CTX_STATUS_CUSTOM_TYPE,
				data: {
					title: "Magic Embed",
					text: "Embedding history…",
					level: "info",
					details: { completed: 2 },
				},
			},
		]);
		expect(sent).toBe(0);
	});

	it("keeps a real prompt newest at Pi and OMP turn boundaries", () => {
		type ParkedMessage = { content: string };
		const createHarness = () => {
			const entries: Array<{ type: string; data: unknown }> = [
				{ type: "user", data: "real prompt" },
			];
			const parked: ParkedMessage[] = [];
			const answered: string[] = [];
			return {
				entries,
				answered,
				appendEntry(type: string, data?: unknown) {
					entries.push({ type, data });
				},
				sendMessage(
					message: ParkedMessage,
					options?: { triggerTurn?: boolean },
				) {
					if (options?.triggerTurn === false) parked.push(message);
				},
				finishTurn() {
					for (const message of parked.splice(0)) {
						entries.push({ type: "user", data: message.content });
						answered.push(message.content);
					}
				},
			};
		};

		const parkedControl = createHarness();
		parkedControl.sendMessage(
			{ content: "Embedding history…" },
			{ triggerTurn: false },
		);
		parkedControl.finishTurn();
		expect(parkedControl.entries.at(-1)).toEqual({
			type: "user",
			data: "Embedding history…",
		});
		expect(parkedControl.answered).toEqual(["Embedding history…"]);

		for (const harness of ["pi", "omp"] as const) {
			const current = createHarness();
			sendCtxStatusMessage(current as unknown as PiMessageSender, {
				title: "Magic Embed",
				text: `Embedding history on ${harness}…`,
				level: "info",
			});
			current.finishTurn();
			expect(current.entries.at(-1)?.type).toBe(CTX_STATUS_CUSTOM_TYPE);
			expect(
				current.entries.findLast((entry) => entry.type === "user"),
			).toEqual({
				type: "user",
				data: "real prompt",
			});
			expect(current.answered).toEqual([]);
		}
	});

	it("registers one ctx-status entry renderer and ignores malformed data", () => {
		let customType = "";
		let renderer:
			| ((
					entry: { data?: CtxStatusEntryData },
					options: unknown,
					theme: unknown,
			  ) => unknown)
			| undefined;
		const pi = {
			registerEntryRenderer(type: string, value: typeof renderer) {
				customType = type;
				renderer = value;
			},
			appendEntry() {},
		} as unknown as PiMessageSender;

		expect(registerCtxStatusEntryRenderer(pi)).toBe(true);
		expect(customType).toBe(CTX_STATUS_CUSTOM_TYPE);
		expect(renderer).toBeDefined();
		expect(
			renderer?.({ data: undefined }, { expanded: false }, {}),
		).toBeUndefined();
	});

	it("keeps statuses model-invisible on Pi 0.80.2 without entry renderers", () => {
		const appended: Array<{ customType: string; data: unknown }> = [];
		let sent = 0;
		const pi = {
			appendEntry(customType: string, data?: unknown) {
				appended.push({ customType, data });
			},
			sendMessage() {
				sent += 1;
			},
		} as unknown as PiMessageSender;

		expect(registerCtxStatusEntryRenderer(pi)).toBe(false);
		sendCtxStatusMessage(pi, { title: "Magic Status", text: "Ready" });

		expect(appended).toEqual([
			{
				customType: CTX_STATUS_CUSTOM_TYPE,
				data: { title: "Magic Status", text: "Ready" },
			},
		]);
		expect(sent).toBe(0);
	});

	it("keeps progress notifications short and routes detailed results to a dialog", () => {
		expect(
			shouldShowCtxStatusDialog({
				title: "/ctx-dream",
				text: "Starting…",
				level: "info",
			}),
		).toBe(false);
		expect(
			shouldShowCtxStatusDialog({
				title: "/ctx-flush",
				text: "Complete",
				level: "success",
			}),
		).toBe(true);
		expect(
			shouldShowCtxStatusDialog({
				title: "/ctx-status",
				text: "Detailed status",
				level: "info",
				rpcDisplay: "dialog",
			}),
		).toBe(true);
	});

	it("renders RPC detail output through Pi custom UI", async () => {
		let rendered: string[] = [];
		let closed = false;
		let options: unknown;
		const ctx = {
			ui: {
				async custom(factory: unknown, customOptions: unknown) {
					options = customOptions;
					const create = factory as (...args: unknown[]) => {
						render: (width: number) => string[];
						handleInput: (data: string) => void;
					};
					const component = create(
						{},
						{
							fg: (_name: string, text: string) => text,
							bold: (text: string) => text,
						},
						{},
						() => {
							closed = true;
						},
					);
					rendered = component.render(92);
					component.handleInput("\r");
				},
			},
		};

		const shown = await showCtxStatusDialog(ctx as never, {
			title: "/ctx-flush",
			text: "## /ctx-flush\n\nDetailed result",
			level: "success",
		});
		expect(shown).toBe(true);

		expect(rendered.join("\n")).toContain("Detailed result");
		expect(closed).toBe(true);
		expect(options).toEqual({
			overlay: true,
			overlayOptions: { anchor: "center", width: 92 },
		});
	});

	it("falls back when Pi RPC resolves custom without invoking its factory", async () => {
		const notifications: string[] = [];
		const ctx = {
			mode: "rpc",
			ui: {
				custom: async () => undefined,
				notify: (text: string) => notifications.push(text),
			},
		};
		expect(
			await showCtxStatusDialog(ctx as never, {
				title: "/ctx-status",
				text: "Detailed status",
				rpcDisplay: "dialog",
			}),
		).toBe(false);

		sendCtxStatusMessage(
			{ appendEntry() {} } as never,
			{
				title: "/ctx-status",
				text: "Detailed status",
				rpcDisplay: "dialog",
			},
			undefined,
			ctx as never,
		);
		await new Promise((resolve) => setTimeout(resolve, 0));
		expect(notifications).toEqual(["Detailed status"]);
	});

	it("does not duplicate a dialog as a notification on a custom-capable host", async () => {
		let factories = 0;
		let notifications = 0;
		const ctx = {
			mode: "rpc",
			ui: {
				custom: async (factory: (...args: unknown[]) => unknown) => {
					factories += 1;
					factory(
						{},
						{
							fg: (_name: string, text: string) => text,
							bold: (text: string) => text,
						},
						{},
						() => {},
					);
				},
				notify: () => {
					notifications += 1;
				},
			},
		};
		sendCtxStatusMessage(
			{ appendEntry() {} } as never,
			{ title: "/ctx-status", text: "Detailed", rpcDisplay: "dialog" },
			undefined,
			ctx as never,
		);
		await new Promise((resolve) => setTimeout(resolve, 0));
		expect(factories).toBe(1);
		expect(notifications).toBe(0);
	});

	it("falls back to a notification when custom rejects", async () => {
		const notifications: string[] = [];
		const ctx = {
			mode: "rpc",
			ui: {
				custom: async () => {
					throw new Error("unsupported");
				},
				notify: (text: string) => notifications.push(text),
			},
		};
		sendCtxStatusMessage(
			{ appendEntry() {} } as never,
			{ title: "/ctx-status", text: "Detailed", rpcDisplay: "dialog" },
			undefined,
			ctx as never,
		);
		await new Promise((resolve) => setTimeout(resolve, 0));
		expect(notifications).toEqual(["Detailed"]);
	});

	it("suppresses a late custom failure fallback after lifecycle abort", async () => {
		let rejectCustom!: (error: Error) => void;
		let notifications = 0;
		const controller = new AbortController();
		const ctx = {
			mode: "rpc",
			ui: {
				custom: () =>
					new Promise<undefined>((_resolve, reject) => {
						rejectCustom = reject;
					}),
				notify: () => {
					notifications += 1;
				},
			},
		};
		sendCtxStatusMessage(
			{ appendEntry() {} } as never,
			{ title: "/ctx-status", text: "Detailed", rpcDisplay: "dialog" },
			undefined,
			ctx as never,
			controller.signal,
		);
		controller.abort();
		rejectCustom(new Error("host disposed"));
		await new Promise((resolve) => setTimeout(resolve, 0));
		expect(notifications).toBe(0);
	});

	it("suppresses a late no-op custom fallback after lifecycle abort", async () => {
		let resolveCustom!: (value: undefined) => void;
		let notifications = 0;
		const controller = new AbortController();
		const ctx = {
			mode: "rpc",
			ui: {
				custom: () =>
					new Promise<undefined>((resolve) => {
						resolveCustom = resolve;
					}),
				notify: () => {
					notifications += 1;
				},
			},
		};
		sendCtxStatusMessage(
			{ appendEntry() {} } as never,
			{ title: "/ctx-status", text: "Detailed", rpcDisplay: "dialog" },
			undefined,
			ctx as never,
			controller.signal,
		);
		controller.abort();
		resolveCustom(undefined);
		await new Promise((resolve) => setTimeout(resolve, 0));
		expect(notifications).toBe(0);
	});

	it.each([
		"no-op",
		"failed",
	] as const)("suppresses the fallback notification when a %s dialog settles after a session switch", async (outcome) => {
		const skipped: string[] = [];
		const notifications: string[] = [];
		const entries: unknown[] = [];
		let activeSession = "source";
		const { promise, resolve, reject } = Promise.withResolvers<undefined>();
		const ctx = {
			mode: "rpc",
			ui: {
				custom: () => promise,
				notify: (text: string) => notifications.push(text),
			},
		};
		sendCtxStatusMessage(
			{ appendEntry: (_type, data) => entries.push(data) },
			{ title: "/ctx-recomp", text: "Complete", level: "success" },
			undefined,
			ctx as never,
			undefined,
			() => {
				if (activeSession === "source") return true;
				skipped.push(activeSession);
				return false;
			},
		);
		expect(entries).toHaveLength(1);
		activeSession = "destination";
		if (outcome === "failed") reject(new Error("unsupported"));
		else resolve(undefined);
		await new Promise((done) => setTimeout(done, 0));
		expect(notifications).toEqual([]);
		expect(skipped).toEqual(["destination"]);
	});
});
