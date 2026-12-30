import { createHash } from "node:crypto";

type Token = number | string | Uint8Array;
export interface HostPrefixRecord {
    tokens: Token[];
    bytes: number;
}

const typedArrayName = Object.getOwnPropertyDescriptor(
    Object.getPrototypeOf(Uint8Array.prototype),
    Symbol.toStringTag,
)?.get;

export function recordHostPrefix(messages: readonly unknown[], end: number): HostPrefixRecord {
    const tokens: Token[] = [];
    let bytes = 16;
    const literal = (code: string) => {
        tokens.push(code.charCodeAt(0));
        bytes += 16;
    };
    const text = (type: string, value: string) => {
        tokens.push(type, value);
        bytes += 32 + 2 * value.length;
    };
    const binary = (value: Uint8Array) => {
        // Other hooks can change the live bytes; strings need no copy.
        tokens.push(new Uint8Array(value));
        bytes += 80 + value.byteLength;
    };
    const visit = (value: unknown): void => {
        if (typeof value === "string") text("s", value);
        else if (typeof value === "number") text("n", Object.is(value, -0) ? "-0" : String(value));
        else if (typeof value === "boolean") literal(value ? "t" : "f");
        else if (value === null) literal("0");
        else if (value === undefined) literal("u");
        else if (ArrayBuffer.isView(value)) {
            text("v", typedArrayName?.call(value) ?? "DataView");
            binary(new Uint8Array(value.buffer, value.byteOffset, value.byteLength));
        } else if (value instanceof ArrayBuffer) binary(new Uint8Array(value));
        else if (Array.isArray(value)) {
            literal("[");
            for (let index = 0; index < value.length; index++) {
                if (Object.hasOwn(value, index)) visit(value[index]);
                else literal("h");
            }
            literal("]");
        } else if (typeof value === "object") {
            literal("{");
            for (const key in value) {
                if (!Object.hasOwn(value, key)) continue;
                text("s", key);
                visit((value as Record<string, unknown>)[key]);
            }
            literal("}");
        } else if (typeof value === "bigint") text("i", value.toString());
        else literal(typeof value === "function" ? "x" : "y");
    };
    for (let index = 0; index < end; index++) {
        if (Object.hasOwn(messages, index)) visit(messages[index]);
        else literal("h");
    }
    return { tokens, bytes };
}

const CHUNK = 16 * 1024;
const SLICE_BYTES = 256 * 1024;
const SLICE_STEPS = 2048;

/** Consume a one-shot record, releasing completed fields between slices. */
export async function digestHostPrefix(
    current: () => HostPrefixRecord | undefined,
): Promise<string | undefined> {
    const hash = createHash("sha256");
    const chunks: string[] = [];
    let index = 0;
    let offset = 0;
    const flush = () => {
        if (chunks.length === 0) return;
        // UTF-8 does not preserve distinct lone surrogates.
        hash.update(chunks.join(""), "utf16le");
        chunks.length = 0;
    };
    const advance = (): "done" | "more" | "evicted" => {
        const record = current();
        if (!record) return "evicted";
        const { tokens } = record;
        const start = index;
        let bytes = 0;
        for (
            let steps = 0;
            index < tokens.length && steps < SLICE_STEPS && bytes < SLICE_BYTES;
            steps++
        ) {
            const token = tokens[index];
            if (token === undefined) throw new Error("Missing replay anchor token");
            if (typeof token === "number") {
                chunks.push(String.fromCharCode(token));
                bytes += 2;
                index++;
            } else if (typeof token === "string") {
                const value = tokens[index + 1];
                if (typeof value !== "string") throw new Error("Missing replay anchor text");
                if (offset === 0) chunks.push(`${token}${value.length}:`);
                const end = Math.min(value.length, offset + CHUNK);
                chunks.push(value.slice(offset, end));
                bytes += (end - offset) * 2 + 16;
                offset = end === value.length ? 0 : end;
                if (offset === 0) index += 2;
            } else {
                if (offset === 0) chunks.push(`b${token.byteLength}:`);
                flush();
                const end = Math.min(token.byteLength, offset + CHUNK);
                hash.update(token.subarray(offset, end));
                bytes += end - offset + 16;
                offset = end === token.byteLength ? 0 : end;
                if (offset === 0) index++;
            }
        }
        flush();
        // Never retain the covered images for the duration of the whole hash.
        // index stays on the first token of a field until its final chunk.
        tokens.fill(0, start, index);
        return index === tokens.length ? "done" : "more";
    };
    for (;;) {
        const result = advance();
        if (result === "evicted") return undefined;
        if (result === "done") return hash.digest("hex");
        // On Bun 1.4.4, a promise that a setImmediate callback resolves can continue
        // more than 100 ms later. A timer does not have this delay.
        await new Promise<void>((resume) => setTimeout(resume, 0));
    }
}
