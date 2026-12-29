import { homedir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

export function normalizePiPath(input: string): string {
	if (
		process.platform === "win32" &&
		!input.startsWith("//") &&
		!input.includes("\\")
	) {
		const drive = /^\/(?:mnt\/|cygdrive\/)?([a-z])(?:\/(.*))?$/i.exec(input);
		if (drive)
			return `${drive[1].toUpperCase()}:\\${drive[2]?.replaceAll("/", "\\") ?? ""}`;
	}
	if (input === "~") return homedir();
	if (
		input.startsWith("~/") ||
		(process.platform === "win32" && input.startsWith("~\\"))
	) {
		return join(homedir(), input.slice(2));
	}
	return input.startsWith("file://") ? fileURLToPath(input) : input;
}

export function getPiAgentSettingsDir(): string {
	const override = process.env.PI_CODING_AGENT_DIR;
	return override ? normalizePiPath(override) : join(homedir(), ".pi", "agent");
}
