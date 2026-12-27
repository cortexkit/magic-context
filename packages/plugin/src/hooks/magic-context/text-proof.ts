import { knownTextFacts } from "./known-texts";

export type TextProofHash = Pick<typeof Bun.hash, "xxHash3" | "wyhash">;

export const textProofHash: TextProofHash | null =
    typeof Bun !== "undefined" &&
    typeof Bun.hash?.xxHash3 === "function" &&
    typeof Bun.hash?.wyhash === "function"
        ? Bun.hash
        : null;

export const LITERAL_TEXT_UNITS = 256;
export const TEXT_PROOF_BYTES = 144;
const isWellFormed = (String.prototype as { isWellFormed?: () => boolean }).isWellFormed;

/** A JSON object with the same fields is not a proof. */
export class TextProof {
    constructor(
        readonly length: number,
        readonly first: bigint,
        readonly second: bigint,
    ) {}
}

/**
 * Checking a proof hashes the string on every pass. Without Bun's fast hashes,
 * keep the text and compare it directly. Keep lone surrogates too: the hashes
 * read UTF-8, where different lone surrogates become the same character.
 */
export function retainText(text: string, hash: TextProofHash | null): string | TextProof {
    if (!hash || text.length <= LITERAL_TEXT_UNITS) return text;
    return textProof(text, hash) ?? text;
}

/** Null for a text with lone surrogates. */
function textProof(text: string, hash: TextProofHash): TextProof | null {
    // Only the process hash can share its proofs. A test can supply a different hash.
    const facts = hash === textProofHash ? knownTextFacts(text) : undefined;
    if (facts?.proof !== undefined) return facts.proof;
    const proof = isWellFormed?.call(text)
        ? new TextProof(text.length, hash.xxHash3(text), hash.wyhash(text))
        : null;
    if (facts) facts.proof = proof;
    return proof;
}

export function matchesTextProof(
    proof: TextProof,
    text: string,
    hash: TextProofHash | null,
): boolean {
    if (proof.length !== text.length || hash === null) return false;
    const current = textProof(text, hash);
    return current !== null && proof.first === current.first && proof.second === current.second;
}
