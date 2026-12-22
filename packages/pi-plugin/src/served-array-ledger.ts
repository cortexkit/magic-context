import { createHash } from "node:crypto";
import {
	closeSync,
	fstatSync,
	ftruncateSync,
	openSync,
	readFileSync,
	readSync,
	statSync,
} from "node:fs";
import * as path from "node:path";
import {
	getPiServedArrayBodiesFilePath,
	getPiServedArrayDigestsFilePath,
	getPiServedTagNumbersFilePath,
	PI_SERVED_ARRAY_BODIES_DIR,
	PI_SERVED_ARRAY_DIGESTS_DIR,
	registerPiServedSessionRemovalHook,
	withPiServedLedgerMutex,
} from "@magic-context/core/features/magic-context/pi-served-array-files";
import { BoundedSessionMap } from "@magic-context/core/shared/bounded-session-map";
import { getMagicContextStorageDir } from "@magic-context/core/shared/data-path";
import { log } from "@magic-context/core/shared/logger";
import {
	ensureStorageDirectorySync,
	writeStorageFileAtomicSync,
	writeStorageFileSync,
} from "@magic-context/core/shared/storage-permissions";
import { PiContextSupersededError } from "./pi-context-budget";
import type { PiLkgSerializedOutput } from "./pi-lkg";
import {
	PiServedEnvelopeUnavailable,
	readPiCommittedServedNumbers,
} from "./pi-served-identities";

export const PI_SERVED_ARRAY_TAIL_MESSAGES = 40;
export const PI_SERVED_ARRAY_BODY_CAPTURE_ENV =
	"MAGIC_CONTEXT_PI_SERVED_BODY_CAPTURE";
export const PI_SERVED_DIGEST_MAX_BYTES = 1024 * 1024;
export const PI_SERVED_DIGEST_RETAIN_RECORDS = 256;
const TAIL_READ_CHUNK_BYTES = 16 * 1024;
const FLUSH_DELAY_MS = 25;
const zeroTailWarnings = new BoundedSessionMap<Set<string>>(1000);

function noteZeroTail(
	sessionId: string,
	filePath: string,
	total: number,
	zeros: number,
): void {
	const warnings = zeroTailWarnings.get(sessionId) ?? new Set<string>();
	const key = `${filePath}:${total}:${zeros}`;
	if (warnings.has(key)) return;
	warnings.add(key);
	zeroTailWarnings.set(sessionId, warnings);
	log(
		`[magic-context][pi] WARNING unwritten served-ledger tail session=${sessionId} file=${filePath} ignored_zero_bytes=${zeros} retained_bytes=${total - zeros} total_bytes=${total}`,
	);
}

class PiServedTailUnavailable extends PiServedEnvelopeUnavailable {
	constructor(readonly completeNumbers: ReadonlySet<number>) {
		super(
			"Torn Pi served-number tail; committed served-number envelope required to prevent identity reuse",
		);
	}
}

function readLedgerLines(
	filePath: string,
	sessionId: string,
): { lines: string[]; torn: boolean } {
	let bytes: Buffer;
	try {
		bytes = readFileSync(filePath);
	} catch (error) {
		if ((error as NodeJS.ErrnoException).code === "ENOENT")
			return { lines: [], torn: false };
		throw new PiServedEnvelopeUnavailable(
			`Pi served ledger unreadable: ${filePath}`,
			{ cause: error },
		);
	}
	let end = bytes.length;
	while (end > 0 && bytes[end - 1] === 0) end--;
	// Only a zero-only suffix on a record boundary is unwritten space. Embedded
	// NULs, including those inside a newline-terminated row, are corruption.
	if (end < bytes.length && (end === 0 || bytes[end - 1] === 10)) {
		noteZeroTail(sessionId, filePath, bytes.length, bytes.length - end);
		bytes = bytes.subarray(0, end);
	}
	const boundary = bytes.lastIndexOf(10) + 1;
	return {
		lines: bytes.subarray(0, boundary).toString("utf8").split("\n"),
		torn: boundary !== bytes.length,
	};
}

function parseLedgerRow(
	line: string,
	filePath: string,
): Record<string, unknown> {
	try {
		const row = JSON.parse(line);
		if (row && typeof row === "object" && !Array.isArray(row)) return row;
	} catch (error) {
		throw new PiServedEnvelopeUnavailable(
			`Corrupt Pi served ledger JSON record: ${filePath}`,
			{ cause: error },
		);
	}
	throw new PiServedEnvelopeUnavailable(
		`Invalid Pi served ledger record: ${filePath}`,
	);
}

/** Inspect only the suffix on ordinary appends, not the growing ledger body. */
function repairZeroTail(filePath: string, allowTornIdentity = false): void {
	let fd: number;
	try {
		fd = openSync(filePath, "r+");
	} catch (error) {
		if ((error as NodeJS.ErrnoException).code === "ENOENT") return;
		throw error;
	}
	try {
		const size = fstatSync(fd).size;
		let end = size;
		const chunk = Buffer.alloc(Math.min(size, 4096));
		while (end > 0) {
			const start = Math.max(0, end - chunk.length);
			const count = readSync(fd, chunk, 0, end - start, start);
			if (count !== end - start)
				throw new Error("Pi served ledger changed during tail repair");
			let index = count - 1;
			while (index >= 0 && chunk[index] === 0) index--;
			if (index >= 0) {
				end = start + index + 1;
				if (chunk[index] === 10) break;
				if (!allowTornIdentity)
					throw new PiServedEnvelopeUnavailable(
						`Torn Pi served ledger tail; refusing append: ${filePath}`,
					);
				// The committed envelope was checked by the identity reader. Discard
				// only its incomplete mirror row, never a complete historical record.
				const newline = chunk.lastIndexOf(10, index);
				if (newline >= 0) {
					end = start + newline + 1;
					break;
				}
				end = start;
			} else end = start;
		}
		if (end !== size) {
			if (fstatSync(fd).size !== size)
				throw new Error("Pi served ledger changed during tail repair");
			ftruncateSync(fd, end);
		}
	} finally {
		closeSync(fd);
	}
}

type JsonMessage = Record<string, unknown>;

export class PiServedIdentityError extends Error {
	constructor(cause: unknown) {
		super("Pi served-number identity could not be persisted or restored", {
			cause,
		});
		this.name = "PiServedIdentityError";
	}
}

export interface PiServedArrayDigestRecord {
	version: 1;
	session_id: string;
	pass_ts: string;
	sequence: number;
	message_count: number;
	sha256: string;
	previous_sha256: string | null;
	first_divergence_message_index: number | null;
	block_vector_start: number;
	block_vectors: string[];
}

interface PreviousPass {
	digest: string;
	serializedMessages: readonly string[];
}

interface IdentityFileStamp {
	dev: number;
	ino: number;
	size: number;
	mtimeMs: number;
}

function identityFileStamp(filePath: string): IdentityFileStamp | undefined {
	try {
		const { dev, ino, size, mtimeMs } = statSync(filePath);
		return { dev, ino, size, mtimeMs };
	} catch (error) {
		if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
		return undefined;
	}
}

function sameIdentityFile(
	a: IdentityFileStamp | undefined,
	b: IdentityFileStamp | undefined,
): boolean {
	return (
		a === b ||
		(a !== undefined &&
			b !== undefined &&
			a.dev === b.dev &&
			a.ino === b.ino &&
			a.size === b.size &&
			a.mtimeMs === b.mtimeMs)
	);
}

interface CaptureOptions {
	/** The saved request plus raw recovery messages assigns no new tag numbers; log bytes without consulting or publishing their identity tables. */
	recoveryWithoutTagState?: boolean;
	/** Managed identities are authoritative in SQLite; JSONL is a post-commit mirror. */
	db?: import("@magic-context/core/shared/sqlite").Database;
	/** Numbers assigned to identities represented by this managed result, not parsed from text. */
	servedTagNumbers?: Iterable<number>;
	assertCurrentPass?: () => void;
	storageDir?: string;
	now?: Date;
	fullBodyCapture?: boolean;
	/** Only the detached serialization captured from these messages in this pass. */
	serializedOutput?: PiLkgSerializedOutput;
}

const previousBySession = new Map<string, PreviousPass>();
const servedTagNumbersBySession = new Map<
	string,
	{ path: string; numbers: Set<number>; stamp: IdentityFileStamp | undefined }
>();
const sequenceBySession = new Map<string, number>();
const pendingLinesByPath = new Map<
	string,
	{ line: string; assertCurrentPass?: () => void }[]
>();
let flushTimer: ReturnType<typeof setTimeout> | null = null;
let swallowedWriteCount = 0;
let lastWriteError: string | null = null;

/** Release transcript-sized state without discarding already queued ledger rows. */
export function clearPiServedArraySession(sessionId: string): void {
	previousBySession.delete(sessionId);
	servedTagNumbersBySession.delete(sessionId);
	sequenceBySession.delete(sessionId);
}

/** Assigned numbers in served records, including earlier process lifetimes. */
export function getPiServedTagNumbers(
	sessionId: string,
	storageDir = getMagicContextStorageDir(),
	db?: import("@magic-context/core/shared/sqlite").Database,
): ReadonlySet<number> {
	if (db) {
		let legacy: ReadonlySet<number>;
		try {
			legacy = getPiServedTagNumbers(sessionId, storageDir);
		} catch (error) {
			if (!(error instanceof PiServedTailUnavailable)) throw error;
			// Mirror failures do not block dispatch, so even a pre-dispatch torn
			// append may describe served identities. Never infer absence from it.
			return new Set([
				...error.completeNumbers,
				...readPiCommittedServedNumbers(db, sessionId, true),
			]);
		}
		try {
			return new Set([
				...legacy,
				...readPiCommittedServedNumbers(db, sessionId),
			]);
		} catch (error) {
			// Unreadable optional SQLite evidence cannot erase valid legacy identities.
			if (error instanceof PiServedEnvelopeUnavailable) return legacy;
			throw error;
		}
	}
	const filePath = getPiServedTagNumbersPath(sessionId, storageDir);
	const stamp = identityFileStamp(filePath);
	const cached = servedTagNumbersBySession.get(sessionId);
	if (cached?.path === filePath && sameIdentityFile(cached.stamp, stamp))
		return cached.numbers;
	const { lines, torn } = readLedgerLines(filePath, sessionId);
	const numbers = new Set<number>();
	for (const line of lines) {
		if (!line.trim()) continue;
		const row = parseLedgerRow(line, filePath);
		if (
			row.version !== 1 ||
			row.session_id !== sessionId ||
			!Array.isArray(row.tag_numbers) ||
			!row.tag_numbers.every(
				(number) => Number.isSafeInteger(number) && number > 0,
			)
		) {
			throw new PiServedEnvelopeUnavailable(
				"Invalid durable Pi served-number record; refusing identity adoption",
			);
		}
		for (const number of row.tag_numbers) numbers.add(number);
	}
	if (torn) throw new PiServedTailUnavailable(numbers);
	// Retain the pre-read stamp: a peer append during the read must invalidate the
	// next lookup rather than certify that the newly appended bytes were parsed.
	servedTagNumbersBySession.set(sessionId, { path: filePath, numbers, stamp });
	return numbers;
}

function readTailOnce(
	fd: number,
	totalSize: number,
	filePath: string,
	sessionId: string,
): { lastLine: string | undefined; torn: boolean } {
	if (totalSize === 0) return { lastLine: undefined, torn: false };

	// Walk backward from EOF in bounded chunks:
	// 1) Skip a zero-only suffix only if it sits on a record boundary (EOF or '\n').
	// 2) Confirm the effective tail ends with '\n'; otherwise it is a torn tail.
	// 3) Read backward from that final '\n' to find the last non-whitespace line.
	let end = totalSize;
	let zeroCount = 0;
	const probe = Buffer.alloc(Math.min(totalSize, TAIL_READ_CHUNK_BYTES));
	while (end > 0) {
		const start = Math.max(0, end - probe.length);
		const len = end - start;
		const count = readSync(fd, probe, 0, len, start);
		if (count !== len) {
			throw new PiServedEnvelopeUnavailable(
				`Pi served ledger changed during read: ${filePath}`,
			);
		}
		let idx = count - 1;
		while (idx >= 0 && probe[idx] === 0) {
			idx--;
			zeroCount++;
		}
		if (idx >= 0) {
			end = start + idx + 1;
			break;
		}
		end = start;
	}

	// Determine if the stripped zero suffix was on a valid record boundary.
	let effectiveEnd = totalSize;
	if (zeroCount > 0) {
		let boundaryByte: number | undefined;
		if (end > 0) {
			const one = Buffer.alloc(1);
			if (readSync(fd, one, 0, 1, end - 1) === 1) boundaryByte = one[0];
		}
		if (end === 0 || boundaryByte === 10) {
			noteZeroTail(sessionId, filePath, totalSize, zeroCount);
			effectiveEnd = end;
		}
	}

	if (effectiveEnd === 0) return { lastLine: undefined, torn: false };

	const lastByte = Buffer.alloc(1);
	if (readSync(fd, lastByte, 0, 1, effectiveEnd - 1) !== 1) {
		throw new PiServedEnvelopeUnavailable(
			`Pi served ledger changed during read: ${filePath}`,
		);
	}
	if (lastByte[0] !== 10) {
		// Digests flush after dispatch. A partially written trailing row cannot
		// authorize replay of an older complete digest.
		return { lastLine: undefined, torn: true };
	}

	// Walk backward from effectiveEnd - 1 to locate the last non-blank complete line.
	let cursor = effectiveEnd - 1; // points at the trailing '\n'
	let trailingChunks: Buffer[] = [];
	while (cursor > 0) {
		const start = Math.max(0, cursor - probe.length);
		const len = cursor - start;
		const chunk = Buffer.allocUnsafe(len);
		const count = readSync(fd, chunk, 0, len, start);
		if (count !== len) {
			throw new PiServedEnvelopeUnavailable(
				`Pi served ledger changed during read: ${filePath}`,
			);
		}
		// Scan backward through newline-delimited segments inside this chunk.
		let segEnd = len;
		while (segEnd > 0) {
			const nl = chunk.lastIndexOf(10, segEnd - 1);
			if (nl >= 0) {
				const segment = chunk.subarray(nl + 1, segEnd);
				const fullLine =
					trailingChunks.length > 0
						? Buffer.concat([segment, ...trailingChunks]).toString("utf8")
						: segment.toString("utf8");
				trailingChunks = [];
				if (fullLine.trim()) {
					return { lastLine: fullLine, torn: false };
				}
				segEnd = nl;
			} else {
				trailingChunks.unshift(chunk.subarray(0, segEnd));
				break;
			}
		}
		cursor = start;
	}
	if (trailingChunks.length > 0) {
		const fullLine = Buffer.concat(trailingChunks).toString("utf8");
		if (fullLine.trim()) return { lastLine: fullLine, torn: false };
	}
	return { lastLine: undefined, torn: false };
}

function readLastLedgerLineFromTail(
	filePath: string,
	sessionId: string,
): { lastLine: string | undefined; torn: boolean } {
	let fd: number;
	try {
		fd = openSync(filePath, "r");
	} catch (error) {
		if ((error as NodeJS.ErrnoException).code === "ENOENT")
			return { lastLine: undefined, torn: false };
		throw new PiServedEnvelopeUnavailable(
			`Pi served ledger unreadable: ${filePath}`,
			{ cause: error },
		);
	}
	try {
		// Re-check file size after reading the tail so a peer append starting right
		// after the initial fstat cannot hide a newer (or torn) record behind an
		// older digest. Re-read once on growth, and refuse if it keeps changing.
		for (let attempt = 0; attempt < 2; attempt++) {
			const totalSize = fstatSync(fd).size;
			const result = readTailOnce(fd, totalSize, filePath, sessionId);
			if (fstatSync(fd).size === totalSize) return result;
		}
		throw new PiServedEnvelopeUnavailable(
			`Pi served ledger changed during read: ${filePath}`,
		);
	} catch (error) {
		if (error instanceof PiServedEnvelopeUnavailable) throw error;
		throw new PiServedEnvelopeUnavailable(
			`Pi served ledger unreadable: ${filePath}`,
			{ cause: error },
		);
	} finally {
		try {
			closeSync(fd);
		} catch {
			// Do not mask an earlier read error.
		}
	}
}

export function getPiLastServedDigest(
	sessionId: string,
	storageDir = getMagicContextStorageDir(),
): string | undefined {
	const previous = previousBySession.get(sessionId);
	if (previous) return previous.digest;
	const filePath = getPiServedArrayLedgerPath(sessionId, storageDir);
	const { lastLine, torn } = readLastLedgerLineFromTail(filePath, sessionId);
	// Digests flush after dispatch. An older complete digest cannot prove the
	// bytes of a possibly served, partially written newer request.
	if (torn)
		throw new PiServedEnvelopeUnavailable(
			"Torn Pi served digest tail; exact-byte replay evidence unavailable",
		);
	if (lastLine === undefined) return undefined;
	const last = parseLedgerRow(lastLine, filePath);
	if (
		last.version !== 1 ||
		last.session_id !== sessionId ||
		typeof last.sha256 !== "string" ||
		!/^[a-f0-9]{64}$/.test(last.sha256) ||
		!Number.isSafeInteger(last.sequence) ||
		Number(last.sequence) < 1 ||
		!Number.isSafeInteger(last.message_count) ||
		Number(last.message_count) < 0
	)
		throw new PiServedEnvelopeUnavailable(
			`Invalid Pi served digest record: ${filePath}`,
		);
	return last.sha256;
}

/** Keep returned bytes as identity evidence even when a changed input shape prevents replay. */
export function getPiLastServedArray(sessionId: string): string | undefined {
	const previous = previousBySession.get(sessionId);
	return previous ? `[${previous.serializedMessages.join(",")}]` : undefined;
}

/**
 * The first `count` messages of the last served request, parsed on their own
 * so a pass can compare its history head without parsing the whole request.
 * Null when nothing was served in this process or a message cannot be read.
 */
export function getPiLastServedLeading(
	sessionId: string,
	count: number,
): unknown[] | null {
	const previous = previousBySession.get(sessionId);
	if (!previous) return null;
	try {
		return previous.serializedMessages
			.slice(0, count)
			.map((message) => JSON.parse(message) as unknown);
	} catch {
		return null;
	}
}

function sha256(value: string): string {
	return createHash("sha256").update(value).digest("hex");
}

export function getPiServedArrayLedgerPath(
	sessionId: string,
	storageDir = getMagicContextStorageDir(),
): string {
	return getPiServedArrayDigestsFilePath(sessionId, storageDir);
}

export function getPiServedArrayBodyPath(
	sessionId: string,
	storageDir = getMagicContextStorageDir(),
): string {
	return getPiServedArrayBodiesFilePath(sessionId, storageDir);
}

export function getPiServedTagNumbersPath(
	sessionId: string,
	storageDir = getMagicContextStorageDir(),
): string {
	return getPiServedTagNumbersFilePath(sessionId, storageDir);
}

function fullBodyCaptureEnabled(): boolean {
	const value = process.env[PI_SERVED_ARRAY_BODY_CAPTURE_ENV]
		?.trim()
		.toLowerCase();
	return value === "1" || value === "true" || value === "yes" || value === "on";
}

function serializeMessage(message: unknown): string {
	return JSON.stringify(message) ?? "null";
}

function firstDivergence(
	previous: readonly string[],
	current: readonly string[],
): number {
	const sharedLength = Math.min(previous.length, current.length);
	for (let index = 0; index < sharedLength; index += 1) {
		if (previous[index] !== current[index]) return index;
	}
	return previous.length === current.length ? -1 : sharedLength;
}

function byteLength(value: unknown): number {
	return Buffer.byteLength(JSON.stringify(value) ?? "null");
}

function blockVector(message: unknown): string {
	if (!message || typeof message !== "object") return "unknown:message(0)";
	const record = message as JsonMessage;
	const role = typeof record.role === "string" ? record.role : "unknown";
	const content = record.content;
	if (typeof content === "string") {
		return `${role}:text(${Buffer.byteLength(content)})`;
	}
	if (!Array.isArray(content)) {
		return `${role}:none(0)`;
	}
	if (content.length === 0) return `${role}:empty(0)`;
	const blocks = content.map((block) => {
		const type =
			block && typeof block === "object" && "type" in block
				? String((block as { type?: unknown }).type ?? "unknown")
				: typeof block;
		return `${type}(${byteLength(block)})`;
	});
	return `${role}:${blocks.join(",")}`;
}

function recordWriteFailure(error: unknown): void {
	try {
		swallowedWriteCount += 1;
		lastWriteError = error instanceof Error ? error.message : String(error);
		log("[magic-context][pi] served-array digest ledger write failed", error);
	} catch {
		// Observability must never interfere with the provider request.
	}
}

function isDigestLedgerPath(filePath: string): boolean {
	return path.basename(path.dirname(filePath)) === PI_SERVED_ARRAY_DIGESTS_DIR;
}

function isBodyLedgerPath(filePath: string): boolean {
	return path.basename(path.dirname(filePath)) === PI_SERVED_ARRAY_BODIES_DIR;
}

function compactDigestLedgerIfOversized(filePath: string): void {
	if (!isDigestLedgerPath(filePath)) return;
	let size: number;
	try {
		size = statSync(filePath).size;
	} catch {
		return;
	}
	if (size <= PI_SERVED_DIGEST_MAX_BYTES) return;
	const bytes = readFileSync(filePath);
	const boundary = bytes.lastIndexOf(10) + 1;
	if (boundary !== bytes.length) return;
	const records = bytes
		.subarray(0, boundary)
		.toString("utf8")
		.split("\n")
		.filter((line) => line.trim().length > 0);
	// If the file already has <= 256 records (e.g. abnormally wide rows), skip
	// rewriting on every subsequent append; only compact when trimming drops rows.
	if (records.length <= PI_SERVED_DIGEST_RETAIN_RECORDS) return;
	const retained = records.slice(-PI_SERVED_DIGEST_RETAIN_RECORDS);
	const content = retained.length > 0 ? `${retained.join("\n")}\n` : "";
	writeStorageFileAtomicSync(filePath, content);
}

function appendPendingLines(filePath: string, lines: string[]): void {
	try {
		ensureStorageDirectorySync(path.dirname(filePath));
		const write = () => {
			repairZeroTail(filePath);
			writeStorageFileSync(filePath, lines.join(""), {
				encoding: "utf8",
				flag: "a",
			});
			compactDigestLedgerIfOversized(filePath);
		};
		if (isDigestLedgerPath(filePath) || isBodyLedgerPath(filePath)) {
			withPiServedLedgerMutex(filePath, write);
		} else {
			write();
		}
	} catch (error) {
		recordWriteFailure(error);
	}
}

/** Flush queued records. Context passes only enqueue; filesystem work runs later. */
export function flushPiServedArrayLedger(): void {
	if (flushTimer) {
		clearTimeout(flushTimer);
		flushTimer = null;
	}
	if (pendingLinesByPath.size === 0) return;
	const pending = [...pendingLinesByPath.entries()];
	pendingLinesByPath.clear();
	for (const [filePath, lines] of pending) {
		const admitted = lines
			.filter((item) => {
				try {
					item.assertCurrentPass?.();
					return true;
				} catch (error) {
					// A deferred capture can outlive its pass. Discard that capture quietly;
					// unexpected ownership failures still need a diagnostic.
					if (error instanceof PiContextSupersededError) return false;
					log(
						"[magic-context][pi] DISCARDED CONTEXT RESULT: queued served capture",
						error,
					);
					return false;
				}
			})
			.map((item) => item.line);
		if (admitted.length) appendPendingLines(filePath, admitted);
	}
}

function scheduleFlush(): void {
	if (flushTimer) return;
	flushTimer = inRootAsyncContext(() =>
		setTimeout(flushPiServedArrayLedger, FLUSH_DELAY_MS),
	);
	flushTimer.unref?.();
}

function enqueue(
	filePath: string,
	line: string,
	assertCurrentPass?: () => void,
): void {
	const pending = pendingLinesByPath.get(filePath);
	if (pending) pending.push({ line, assertCurrentPass });
	else pendingLinesByPath.set(filePath, [{ line, assertCurrentPass }]);
	scheduleFlush();
}

/**
 * Record the exact AgentMessage array returned to Pi for this provider pass.
 * Only a digest and the newest 40 shape vectors are retained by default; body
 * bytes are written separately only when MAGIC_CONTEXT_PI_SERVED_BODY_CAPTURE
 * is explicitly enabled.
 */
export function capturePiServedArray(
	sessionId: string,
	messages: readonly unknown[],
	options: CaptureOptions = {},
): PiServedArrayDigestRecord | undefined {
	options.assertCurrentPass?.();
	let identityPersistenceFailed = false;
	try {
		const serializedMessages =
			options.serializedOutput?.jsonMessages ?? messages.map(serializeMessage);
		const serializedArray =
			options.serializedOutput?.json ?? `[${serializedMessages.join(",")}]`;
		const digest = sha256(serializedArray);
		const storageDir = options.storageDir ?? getMagicContextStorageDir();
		identityPersistenceFailed = true;
		let previousNumbers: ReadonlySet<number> = new Set();
		if (!options.recoveryWithoutTagState) {
			try {
				previousNumbers = getPiServedTagNumbers(sessionId, storageDir);
			} catch (error) {
				if (!(error instanceof PiServedTailUnavailable) || !options.db)
					throw error;
				readPiCommittedServedNumbers(options.db, sessionId, true);
				previousNumbers = error.completeNumbers;
			}
		}
		const managedNumbers = options.recoveryWithoutTagState
			? []
			: (options.servedTagNumbers ?? []);
		identityPersistenceFailed = false;
		const served = new Set(previousNumbers);
		if (options.db && !options.recoveryWithoutTagState) {
			identityPersistenceFailed = true;
			for (const number of readPiCommittedServedNumbers(options.db, sessionId))
				served.add(number);
			for (const number of managedNumbers) {
				if (!served.has(number))
					throw new PiServedIdentityError(
						new Error("Pi identities have no committed LKG"),
					);
			}
			identityPersistenceFailed = false;
		}
		for (const number of managedNumbers) {
			if (Number.isSafeInteger(number) && number > 0) served.add(number);
		}
		const previous = previousBySession.get(sessionId);
		const divergence = previous
			? firstDivergence(previous.serializedMessages, serializedMessages)
			: null;
		const sequence = (sequenceBySession.get(sessionId) ?? 0) + 1;
		const tailStart = Math.max(
			0,
			messages.length - PI_SERVED_ARRAY_TAIL_MESSAGES,
		);
		const record: PiServedArrayDigestRecord = {
			version: 1,
			session_id: sessionId,
			pass_ts: (options.now ?? new Date()).toISOString(),
			sequence,
			message_count: messages.length,
			sha256: digest,
			previous_sha256: previous?.digest ?? null,
			first_divergence_message_index: divergence,
			block_vector_start: tailStart,
			block_vectors: messages.slice(tailStart).map(blockVector),
		};
		options.assertCurrentPass?.();
		const newNumbers = [...served].filter(
			(number) => !previousNumbers.has(number),
		);
		const identityPath = getPiServedTagNumbersPath(sessionId, storageDir);
		if (newNumbers.length) {
			// Managed numbers have already committed with their LKG. Keep a cumulative
			// compatibility mirror, so older releases also honor these identities.
			identityPersistenceFailed = true;
			ensureStorageDirectorySync(path.dirname(identityPath));
			options.assertCurrentPass?.();
			repairZeroTail(identityPath, !!options.db);
			writeStorageFileSync(
				identityPath,
				`${JSON.stringify({ version: 1, session_id: sessionId, tag_numbers: newNumbers })}\n`,
				{
					encoding: "utf8",
					flag: "a",
				},
			);
			identityPersistenceFailed = false;
		}
		options.assertCurrentPass?.();
		// A peer can append other numbers between our read and this mirror write.
		// Invalidate the parsed JSONL cache so the next reader reloads all of them.
		if (newNumbers.length) servedTagNumbersBySession.delete(sessionId);
		enqueue(
			getPiServedArrayLedgerPath(sessionId, storageDir),
			`${JSON.stringify(record)}\n`,
			options.assertCurrentPass,
		);
		if (options.fullBodyCapture ?? fullBodyCaptureEnabled()) {
			const bodyHeader = JSON.stringify({
				version: 1,
				session_id: sessionId,
				pass_ts: record.pass_ts,
				sequence,
				sha256: digest,
			});
			enqueue(
				getPiServedArrayBodyPath(sessionId, storageDir),
				`${bodyHeader.slice(0, -1)},"messages":${serializedArray}}\n`,
				options.assertCurrentPass,
			);
		}
		previousBySession.set(sessionId, { digest, serializedMessages });
		sequenceBySession.set(sessionId, sequence);
		return record;
	} catch (error) {
		options.assertCurrentPass?.();
		if (identityPersistenceFailed) throw new PiServedIdentityError(error);
		recordWriteFailure(error);
		return undefined;
	}
}

export const __test = {
	blockVector,
	firstDivergence,
	fullBodyCaptureEnabled,
	getDiagnostics: () => ({ swallowedWriteCount, lastWriteError }),
	reset(): void {
		flushPiServedArrayLedger();
		previousBySession.clear();
		servedTagNumbersBySession.clear();
		sequenceBySession.clear();
		pendingLinesByPath.clear();
		swallowedWriteCount = 0;
		lastWriteError = null;
		zeroTailWarnings.clear();
	},
};

registerPiServedSessionRemovalHook((sessionId, storageDir, options) => {
	clearPiServedArraySession(sessionId);
	pendingLinesByPath.delete(getPiServedArrayLedgerPath(sessionId, storageDir));
	pendingLinesByPath.delete(getPiServedArrayBodyPath(sessionId, storageDir));
	if (options.removeTagNumbers) {
		pendingLinesByPath.delete(getPiServedTagNumbersPath(sessionId, storageDir));
	}
});

process.once("beforeExit", flushPiServedArrayLedger);

import { inRootAsyncContext } from "@magic-context/core/shared/sqlite";
