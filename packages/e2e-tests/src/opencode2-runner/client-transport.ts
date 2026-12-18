const hostOrigins = new Set<string>();

export function registerOpenCode2Origin(url: string): () => void {
    const origin = new URL(url).origin;
    hostOrigins.add(origin);
    return () => { hostOrigins.delete(origin); };
}

export function installOpenCode2Fetch(): void {
    // The SDK captures global fetch when its client is constructed. Keep this
    // override in the test process and restricted to the registered OC2 hosts.
    const original = globalThis.fetch;
    globalThis.fetch = Object.assign(
        (input: Parameters<typeof fetch>[0], init?: Parameters<typeof fetch>[1]) => {
            if (hostOrigins.size === 0) return original(input, init);
            const url = input instanceof URL ? input : URL.parse(input instanceof Request ? input.url : input);
            // OpenCode 2 closes idle sockets at about 6 s, when the fold test
            // finishes polling for history. Bun can reuse the closing socket and
            // fail before the live host sees the POST. Avoid the test-client pool
            // rather than retry a potentially accepted prompt.
            return original(input, url && hostOrigins.has(url.origin) ? { ...init, keepalive: false } : init);
        },
        { preconnect: original.preconnect },
    );
}
