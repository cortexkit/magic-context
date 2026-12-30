import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { isCompactionEnabled } from "@magic-context/core/config/agent-disable";
import { setHarness } from "@magic-context/core/shared/harness";
import { logImmediately } from "@magic-context/core/shared/logger";
import {
	noteStepsAside,
	ownAppNotice,
	ownAppStartup,
} from "@magic-context/core/shared/own-app-record";
import packageMetadata from "../package.json";
import { loadPiConfigDetailed } from "./config";
import { getPiAgentSettingsDir } from "./pi-agent-settings-dir";
import { piRefusedPayload } from "./pi-dispatch-refused";
import type { PiHarnessKind } from "./pi-harness-kind";

export function readPiStartupOwnership(harness: PiHarnessKind) {
	if (harness !== "pi") return undefined;
	try {
		return ownAppStartup("pi", getPiAgentSettingsDir());
	} catch {
		// An unreadable settings path cannot identify this host as Setup-owned.
		return undefined;
	}
}

export function stepAsideForPiOwnership(
	pi: ExtensionAPI,
	ownership: ReturnType<typeof readPiStartupOwnership>,
): boolean {
	if (!ownership || ownership.state === "none") return false;
	const message = ownAppNotice[ownership.state];
	if (!ownership.logged) {
		ownership.logged = true;
		setHarness("pi");
		logImmediately(`[magic-context][pi] ${message}`);
	}
	if (ownership.state === "new_plugin") noteStepsAside(packageMetadata.name);
	pi.on("session_start", (_event, ctx) => {
		if (!ctx.hasUI || ownership.shown) return;
		ownership.shown = true;
		ctx.ui.notify(message, "warning");
	});
	if (ownership.state !== "moving") return true;
	// Hold requests back only where this plugin would manage their history.
	const { config } = loadPiConfigDetailed({ cwd: process.cwd() }, false);
	if (config.enabled && isCompactionEnabled(config)) {
		pi.on("session_before_compact", async () => ({ cancel: true }));
		pi.on("context", (_event, ctx) => {
			ctx.abort();
		});
		// Pi can swallow a hook error. If it continues after abort, this
		// replacement stops serialization before a request can be sent.
		pi.on("before_provider_request", () => piRefusedPayload(message));
	}
	return true;
}
