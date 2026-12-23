export class DeletedSessionTombstones {
    readonly #ids = new Set<string>();
    readonly #active = new Map<string, { count: number; deleted: boolean }>();

    constructor(readonly limit = 1_000) {
        if (!Number.isSafeInteger(limit) || limit < 1) {
            throw new Error("Deleted-session tombstone limit must be a positive integer");
        }
    }

    // An old pass can outlive the bounded deletion history. Keep its invalidation
    // until all overlapping passes for the same host session have unwound.
    beginPass(sessionID: string): () => void {
        const active = this.#active.get(sessionID) ?? {
            count: 0,
            deleted: this.#ids.has(sessionID),
        };
        active.count++;
        this.#active.set(sessionID, active);
        let released = false;
        return () => {
            if (released) return;
            released = true;
            if (--active.count === 0) this.#active.delete(sessionID);
        };
    }

    add(sessionID: string): void {
        const active = this.#active.get(sessionID);
        if (active) active.deleted = true;
        this.#ids.delete(sessionID);
        this.#ids.add(sessionID);
        while (this.#ids.size > this.limit) {
            const oldest = this.#ids.values().next().value;
            if (oldest === undefined) break;
            this.#ids.delete(oldest);
        }
    }

    has(sessionID: string): boolean {
        return this.#ids.has(sessionID) || this.#active.get(sessionID)?.deleted === true;
    }

    // Disposal can precede a queued snapshot callback. Only that pass's
    // release may retire its guard; dropping it here would permit a late write.
    clearHistory(): void {
        this.#ids.clear();
    }

    get historySize(): number {
        return this.#ids.size;
    }
}
