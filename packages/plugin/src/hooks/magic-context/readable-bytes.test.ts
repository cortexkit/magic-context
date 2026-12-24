import { expect, test } from "bun:test";
import { readableBytes } from "./readable-bytes";

test.each([
    [0, "0B"],
    [512, "512B"],
    [1023, "1023B"],
    [1024, "1.0KB"],
    [1229, "1.2KB"],
    [1024 * 1024, "1.0MB"],
    [3.4 * 1024 * 1024, "3.4MB"],
    [5 * 1024 ** 3, "5120.0MB"],
])("writes %d bytes as %s", (bytes, expected) => {
    expect(readableBytes(bytes)).toBe(expected);
});
