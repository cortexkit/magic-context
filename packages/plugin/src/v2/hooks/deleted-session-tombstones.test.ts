import { expect, test } from "bun:test";
import { DeletedSessionTombstones } from "./deleted-session-tombstones";

test("bounds deleted-session tombstones while retaining recent deletions", () => {
    const tombstones = new DeletedSessionTombstones(3);
    for (const id of ["oldest", "middle", "newer", "newest"]) tombstones.add(id);

    expect(tombstones.historySize).toBe(3);
    expect(tombstones.has("oldest")).toBe(false);
    expect(tombstones.has("middle")).toBe(true);
    expect(tombstones.has("newest")).toBe(true);
});

test("refreshes a duplicate tombstone and clears on disposal", () => {
    const tombstones = new DeletedSessionTombstones(2);
    tombstones.add("a");
    tombstones.add("b");
    tombstones.add("a");
    tombstones.add("c");

    expect(tombstones.has("a")).toBe(true);
    expect(tombstones.has("b")).toBe(false);
    tombstones.clearHistory();
    expect(tombstones.historySize).toBe(0);
});

test("an in-flight deletion survives eviction until the last overlapping pass ends", () => {
    const tombstones = new DeletedSessionTombstones(1);
    const first = tombstones.beginPass("active");
    const second = tombstones.beginPass("active");
    const other = tombstones.beginPass("other");
    tombstones.add("active");
    tombstones.add("later");
    expect(tombstones.has("active")).toBe(true);
    expect(tombstones.has("other")).toBe(false);
    first();
    first();
    expect(tombstones.has("active")).toBe(true);
    second();
    other();
    expect(tombstones.has("active")).toBe(false);
    expect(tombstones.has("later")).toBe(true);
    const late = tombstones.beginPass("later");
    tombstones.add("next");
    expect(tombstones.has("later")).toBe(true);
    late();
    expect(tombstones.has("later")).toBe(false);
});

test("disposal clears deletion history without reviving a pending write", () => {
    const tombstones = new DeletedSessionTombstones();
    const release = tombstones.beginPass("pending");
    tombstones.add("pending");
    tombstones.add("idle");
    tombstones.clearHistory();
    expect(tombstones.historySize).toBe(0);
    expect(tombstones.has("idle")).toBe(false);
    expect(tombstones.has("pending")).toBe(true);
    release();
    expect(tombstones.has("pending")).toBe(false);
});
