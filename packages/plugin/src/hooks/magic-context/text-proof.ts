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
    if (!hash || text.length <= LITERAL_TEXT_UNITS || !isWellFormed?.call(text)) return text;
    return new TextProof(text.length, hash.xxHash3(text), hash.wyhash(text));
}

export function matchesTextProof(
    proof: TextProof,
    text: string,
    hash: TextProofHash | null,
): boolean {
    return (
        proof.length === text.length &&
        hash !== null &&
        isWellFormed?.call(text) === true &&
        proof.first === hash.xxHash3(text) &&
        proof.second === hash.wyhash(text)
    );
}
