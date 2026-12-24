/** Write a byte count for people: `512B`, `1.2KB`, `3.4MB`. MB is the largest unit used. */
export function readableBytes(bytes: number): string {
    const kilobytes = bytes / 1024;
    if (kilobytes < 1) return `${bytes}B`;
    const megabytes = kilobytes / 1024;
    return megabytes < 1 ? `${kilobytes.toFixed(1)}KB` : `${megabytes.toFixed(1)}MB`;
}
