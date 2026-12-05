// Only the worker measures its SQLite transactions. Give each read of its
// monotonic clock a distinct tick while leaving the real SQLite I/O intact.
let tick = 0;
Object.defineProperty(performance, "now", { value: () => tick++ });
await import(new URL("./tag-snapshot-worker-pi.ts", import.meta.url).href);
