import type { ChildProcess } from "node:child_process";
import { closeSync, fstatSync, openSync, readSync, readdirSync } from "node:fs";
import { createConnection } from "node:net";
import { join } from "node:path";
import type { MockProvider } from "../mock-provider/server";

const PROBE_MS = 2_000;
const TAIL_BYTES = 20_000;

type Child = Pick<ChildProcess, "pid" | "exitCode" | "signalCode" | "once" | "off">;
type Exit = { code: number | null; signal: NodeJS.Signals | null };

export interface OpenCode1PromptHost {
	child: Child;
	url: string;
	label?: string;
	stdout: () => string;
	stderr: () => string;
	hostLogDirectory?: string;
	pluginLogPath: string;
}

function observeExit(child: Child): Promise<Exit | null> {
	if (child.exitCode !== null || child.signalCode !== null) {
		return Promise.resolve({ code: child.exitCode, signal: child.signalCode });
	}
	return new Promise((resolve) => {
		const finish = (exit: Exit | null) => {
			clearTimeout(timer);
			child.off("exit", exited);
			child.off("close", exited);
			resolve(exit);
		};
		const exited = (code: number | null, signal: NodeJS.Signals | null) => finish({ code, signal });
		const timer = setTimeout(() => finish(null), PROBE_MS);
		child.once("exit", exited);
		child.once("close", exited);
	});
}

async function probeFreshConnection(address: string): Promise<string> {
	const url = new URL(address);
	if (url.protocol !== "http:" || url.hostname !== "127.0.0.1" || !url.port) {
		throw new Error(`Expected an OpenCode 1 loopback listener, got ${address}`);
	}
	return new Promise((resolve) => {
		// Own a new socket so no client pool is involved, and distinguish TCP
		// connect from HTTP response even when the host never sends headers.
		const socket = createConnection({ host: url.hostname, port: Number(url.port) });
		let connected = false;
		let finished = false;
		let prefix = "";
		const finish = (result: string) => {
			if (finished) return;
			finished = true;
			clearTimeout(timer);
			socket.destroy();
			resolve(result);
		};
		const failed = (detail: string) => finish(connected
			? `fresh connection connected but no answer (${detail})`
			: `fresh connection unavailable (${detail})`);
		const timer = setTimeout(() => failed("2 s timeout"), PROBE_MS);
		socket.once("connect", () => {
			connected = true;
			socket.write(`GET /global/health HTTP/1.1\r\nHost: ${url.host}\r\nConnection: close\r\n\r\n`);
		});
		socket.on("data", (chunk: Buffer) => {
			prefix = (prefix + chunk.toString("ascii", 0, 128)).slice(0, 128);
			const status = /^HTTP\/1\.[01] (\d{3})[^\r\n]*\r\n/.exec(prefix)?.[1];
			if (status) finish(`fresh connection answered (HTTP ${status})`);
		});
		socket.once("error", (error: NodeJS.ErrnoException) => {
			if (error.code === "ECONNREFUSED") finish("fresh connection refused");
			else failed(error.code ?? error.message);
		});
		socket.once("close", () => failed("socket closed"));
	});
}

function streamTail(getOutput: () => string): string {
	try {
		return getOutput().slice(-TAIL_BYTES) || "(empty)";
	} catch (error) {
		return `(unavailable: ${error})`;
	}
}

function logTail(path: string): string {
	try {
		const fd = openSync(path, "r");
		try {
			const start = Math.max(0, fstatSync(fd).size - TAIL_BYTES);
			const buffer = Buffer.alloc(TAIL_BYTES);
			const n = readSync(fd, buffer, 0, buffer.length, start);
			return `${path}:\n${buffer.toString("utf8", 0, n) || "(empty)"}`;
		} finally {
			closeSync(fd);
		}
	} catch (error) {
		return `${path}: (unavailable: ${error})`;
	}
}

function latestHostLogTail(directory: string): string {
	try {
		const latest = readdirSync(directory).filter((name) => name.endsWith(".log")).sort().at(-1);
		return latest ? logTail(join(directory, latest)) : `${directory}: (no host log)`;
	} catch (error) {
		return `${directory}: (unavailable: ${error})`;
	}
}

export async function withOpenCode1PromptDiagnostics<T>(
	prompt: () => Promise<T>,
	host: OpenCode1PromptHost,
	mock: Pick<MockProvider, "requestCount" | "requests">,
): Promise<T> {
	const before = mock.requestCount();
	const startedAt = Date.now();
	const started = performance.now();
	try {
		return await prompt();
	} catch (error) {
		const elapsed = Math.round(performance.now() - started);
		try {
			// Take the provider snapshot before waiting: a background request or
			// completed reply during the diagnostic probes is not evidence at rejection.
			const requests = mock.requests().slice(before).map((request) => ({
				arrivalMs: request.receivedAt - startedAt,
				path: request.path,
				reply: request.replyCancelledAt !== undefined ? "cancelled by the client"
					: request.replyFinishedAt !== undefined ? "reply fully sent" : "reply not fully sent",
			}));
			const cancelledSteps = requests.flatMap((request, index) =>
				request.reply === "cancelled by the client" ? [index + 1] : [],
			);
			// The prompt socket can reset before shutdown closes the listener.
			// Probe after exit or after the bounded wait if the host stays alive.
			const exit = await observeExit(host.child);
			const connection = await probeFreshConnection(host.url)
				.catch((cause) => `fresh connection probe failed (${cause})`);
			const processState = exit
				? `host exited (${exit.signal ? `signal ${exit.signal}` : `code ${exit.code}`})`
				: "host still running after 2 s";
			const provider = requests.length === 0
				? "no model request reached the mock"
				: `${requests.length} model request${requests.length === 1 ? "" : "s"} reached the mock during the prompt`;
			const cancelled = cancelledSteps.length === 0 ? ""
				: `; model ${cancelledSteps.length === 1 ? "step" : "steps"} ${cancelledSteps.join(", ")} cancelled by the client`;
			console.error([
				`OpenCode 1 prompt request failed: ${processState}; ${connection}; ${provider}${cancelled}`,
				`${host.label ?? "OpenCode 1"}: pid=${host.child.pid ?? "none"} url=${host.url} exitCode=${exit?.code ?? null} signalCode=${exit?.signal ?? null}`,
				`SDK call rejected after ${elapsed} ms. Provider requests before rejection: ${JSON.stringify(requests)}`,
				`stdout tail:\n${streamTail(host.stdout)}`,
				`stderr tail:\n${streamTail(host.stderr)}`,
				...(host.hostLogDirectory ? [latestHostLogTail(host.hostLogDirectory)] : []),
				logTail(host.pluginLogPath),
			].join("\n"));
		} catch (diagnosticsError) {
			try {
				console.error("Could not collect OpenCode 1 prompt diagnostics:", diagnosticsError);
			} catch {
				// Diagnostics must never replace the original prompt error.
			}
		}
		throw error;
	}
}
