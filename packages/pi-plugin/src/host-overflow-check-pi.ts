import { log } from "@magic-context/core/shared/logger";
import { resolvePiHarnessKind } from "./pi-harness-kind";

/**
 * Optional access to the running host's `isContextOverflow` classifier.
 *
 * Oh My Pi (19.4.1 and 18.2.6) rewrites the import to its legacy shim, which
 * re-exports the running check from `@oh-my-pi/pi-ai/error`. This is the only
 * way to use the host's decision there: its compaction event does not report
 * whether an overflow triggered it.
 *
 * Pi 1.7.0 (npm and compiled) loads this extension as native ESM. The bare
 * import resolves from the extension, not through Pi's module map, so it
 * cannot reach the host's bundled copy. Instead, when Pi announces overflow
 * compaction, `handlePiSessionBeforeCompact` in `index.ts` arms Magic Context's
 * recovery before cancelling Pi's compaction.
 *
 * The import is external and runs on first use. Magic Context's own patterns
 * apply whether or not the host check loads.
 */
export type PiHostOverflowCheck = (message: unknown) => boolean;

type HostOverflowModule = { isContextOverflow?: unknown };

const HOST_PI_AI_MODULE = "@earendil-works/pi-ai";

const importHostModule = (): Promise<HostOverflowModule> =>
	import("@earendil-works/pi-ai") as Promise<HostOverflowModule>;

let loadHostModule: () => Promise<HostOverflowModule> = importHostModule;
let hostCheck: Promise<PiHostOverflowCheck | undefined> | undefined;

/** Load the host's overflow check once; resolves undefined when the host has none. */
export function loadPiHostOverflowCheck(): Promise<
	PiHostOverflowCheck | undefined
> {
	hostCheck ??= resolveHostOverflowCheck();
	return hostCheck;
}

async function resolveHostOverflowCheck(): Promise<
	PiHostOverflowCheck | undefined
> {
	let module: HostOverflowModule;
	try {
		module = await loadHostModule();
	} catch (error) {
		if (resolvePiHarnessKind() === "pi") {
			log(
				"[magic-context] host overflow check is not reachable from an extension on Pi; using Pi's overflow announcement instead",
			);
		} else {
			log(
				`[magic-context] host overflow check unavailable: ${HOST_PI_AI_MODULE} did not load (${error instanceof Error ? error.message : String(error)}); using Magic Context's overflow patterns only`,
			);
		}
		return undefined;
	}
	const check = module?.isContextOverflow;
	if (typeof check !== "function") {
		log(
			`[magic-context] host overflow check unavailable: ${HOST_PI_AI_MODULE} has no isContextOverflow export; using Magic Context's overflow patterns only`,
		);
		return undefined;
	}
	log(
		`[magic-context] host overflow check: using isContextOverflow from ${HOST_PI_AI_MODULE}`,
	);
	// No context window is passed: only the failed reply's own error decides,
	// never a usage figure measured against a window.
	return (message) => {
		try {
			return check(message) === true;
		} catch {
			return false;
		}
	};
}

/**
 * Replace how the host module is imported, and forget the loaded check.
 * Passing undefined restores the real import.
 */
export function __setPiHostOverflowModuleLoaderForTests(
	loader: (() => Promise<HostOverflowModule>) | undefined,
): void {
	loadHostModule = loader ?? importHostModule;
	hostCheck = undefined;
}
