import { afterEach, describe, expect, it, mock, spyOn } from "bun:test";
import { join } from "node:path";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import {
	_resetProjectEmbeddingRegistryForTests,
	_setTestProviderFactoryForProject,
} from "@magic-context/core/features/magic-context/memory/embedding";
import type { EmbeddingProvider } from "@magic-context/core/features/magic-context/memory/embedding-provider";
import { resolveProjectIdentityForSession } from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	embedTextForProject,
	registerProjectInObservationMode,
} from "@magic-context/core/features/magic-context/project-embedding-registry";
import {
	cleanupTestTempDir,
	createTestTempDir,
} from "@magic-context/core/shared/test-temp-dir";
import {
	hostTurn,
	track,
} from "../../plugin/src/features/magic-context/memory/embedding-worker-observer.fixture";
import * as embeddingBootstrap from "./embedding-bootstrap";
import magicContextPiExtension, { __test } from "./index";

const previousConfigHome = process.env.XDG_CONFIG_HOME;
const tempRoots: string[] = [];

afterEach(() => {
	if (previousConfigHome === undefined) delete process.env.XDG_CONFIG_HOME;
	else process.env.XDG_CONFIG_HOME = previousConfigHome;
	for (const root of tempRoots.splice(0)) cleanupTestTempDir(root);
	_resetProjectEmbeddingRegistryForTests();
});

/** The ExtensionAPI surface the extension touches, with its event handlers kept. */
function createPi() {
	const handlers = new Map<
		string,
		Set<(event: unknown, ctx: unknown) => unknown>
	>();
	const pi = {
		events: { on: () => () => {} },
		on: (event: string, handler: (event: unknown, ctx: unknown) => unknown) => {
			const set = handlers.get(event) ?? new Set();
			set.add(handler);
			handlers.set(event, set);
		},
		registerTool: mock(() => {}),
		getActiveTools: () => [],
		setActiveTools: () => {},
		registerFlag: mock(() => {}),
		registerCommand: mock(() => {}),
		registerEntryRenderer: mock(() => {}),
		appendEntry: mock(() => undefined),
		sendMessage: mock(() => undefined),
		sendUserMessage: mock(() => undefined),
	} as unknown as ExtensionAPI;
	return {
		pi,
		async emit(event: string, ctx: unknown) {
			for (const handler of handlers.get(event) ?? []) await handler({}, ctx);
		},
	};
}

/**
 * Starts a Pi runtime whose project uses a test provider standing in for the
 * local one: its disposal ends only when the test releases it, as the local
 * provider's ends only when its worker thread has finished the running
 * inference and exited. The provider is created by one embedding.
 */
async function startRuntimeWithProvider() {
	const root = createTestTempDir("magic-context-pi-shutdown-embedding-").dir;
	tempRoots.push(root);
	process.env.XDG_CONFIG_HOME = join(root, "config");
	// Runtimes other tests left running would keep the registrations alive.
	__test.forgetActivePiRuntimes();
	const disposal = Promise.withResolvers<void>();
	const disposeEntered = Promise.withResolvers<void>();
	const disposeStarted = mock(() => disposeEntered.resolve());
	const provider: EmbeddingProvider = {
		modelId: "shutdown-fixture",
		initialize: async () => true,
		isLoaded: () => true,
		embed: async () => new Float32Array([1, 0]),
		embedBatch: async (texts) => texts.map(() => new Float32Array([1, 0])),
		dispose: () => {
			disposeStarted();
			return disposal.promise;
		},
	};
	_setTestProviderFactoryForProject(() => provider);

	const runtime = createPi();
	await magicContextPiExtension(runtime.pi);
	const identity = resolveProjectIdentityForSession(process.cwd(), false);
	expect(identity).toBeTruthy();
	expect(await embedTextForProject(identity!, "warm")).not.toBeNull();
	return {
		runtime,
		identity: identity!,
		disposeStarted,
		disposeEntered: disposeEntered.promise,
		finishDispose: disposal.resolve,
	};
}

/** Runs session_shutdown and checks it returns only once the disposal is released. */
async function expectShutdownWaitsForDisposal(
	fixture: Awaited<ReturnType<typeof startRuntimeWithProvider>>,
): Promise<void> {
	const ctx = {
		cwd: process.cwd(),
		hasUI: false,
		sessionManager: { getSessionId: () => "ses-shutdown-embedding" },
		ui: { setStatus() {} },
	};
	const drainEntered = Promise.withResolvers<void>();
	const drain = embeddingBootstrap.shutdownPiProjectEmbeddings;
	const observeDrain = spyOn(
		embeddingBootstrap,
		"shutdownPiProjectEmbeddings",
	).mockImplementation((db) => {
		drainEntered.resolve();
		return drain(db);
	});
	const shutdown = track(fixture.runtime.emit("session_shutdown", ctx));
	try {
		await Promise.race([
			Promise.all([drainEntered.promise, fixture.disposeEntered]),
			shutdown.promise,
		]);
		// The drain is the shutdown hook's last action. Once it is entered,
		// any return that skipped awaiting it finishes before the next host turn.
		await hostTurn();
		expect(fixture.disposeStarted).toHaveBeenCalledTimes(1);
		expect(shutdown.settled()).toBe(false);
	} finally {
		fixture.finishDispose();
		observeDrain.mockRestore();
		await shutdown.promise;
	}
	expect(shutdown.settled()).toBe(true);
}

describe("Pi session_shutdown and the embedding worker", () => {
	it("returns only after the embedding provider has been disposed", async () => {
		await expectShutdownWaitsForDisposal(await startRuntimeWithProvider());
	}, 30_000);

	it("also waits for a provider that observation mode retired before the shutdown", async () => {
		const fixture = await startRuntimeWithProvider();
		// Retiring the registration starts the provider's disposal in the
		// background; no registration reaches that provider any more.
		registerProjectInObservationMode(
			{} as never,
			fixture.identity,
			process.cwd(),
			{ provider: "off" },
			"retire the test provider",
		);
		expect(fixture.disposeStarted).toHaveBeenCalledTimes(1);
		await expectShutdownWaitsForDisposal(fixture);
	}, 30_000);
});
