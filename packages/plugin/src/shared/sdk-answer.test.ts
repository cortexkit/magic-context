import { afterEach, beforeEach, describe, expect, type Mock, spyOn, test } from "bun:test";
import * as logger from "./logger";
import { unwrapSdkAnswer } from "./sdk-answer";

const fallback = { fallback: true };
let logged: Mock<typeof logger.log>;

beforeEach(() => {
    logged = spyOn(logger, "log").mockImplementation(() => {});
});
afterEach(() => logged.mockRestore());

describe("unwrapSdkAnswer", () => {
    test.each([
        ["null", null],
        ["a missing response", undefined],
        ["a wrapper with null data", { data: null }],
        ["a wrapper with undefined data", { data: undefined }],
        ["a wrapper with undefined data and error", { data: undefined, error: undefined }],
        ["a wrapper with null data and error", { data: null, error: null }],
    ])("gives the fallback silently for %s", (_name, response) => {
        expect(unwrapSdkAnswer<unknown>(response, fallback)).toBe(fallback);
        expect(logged).not.toHaveBeenCalled();
    });

    test.each([
        ["an object", { id: "ses_1" }],
        ["a list", [1]],
        ["an empty list", []],
        ["false", false],
        ["zero", 0],
        ["an empty text", ""],
    ])("takes %s out of the wrapper", (_name, data) => {
        expect(unwrapSdkAnswer<unknown>({ data }, fallback)).toBe(data);
        expect(unwrapSdkAnswer<unknown>({ data, error: undefined }, fallback)).toBe(data);
    });

    test.each([
        ["an object without a data key", { id: "ses_1" }],
        ["a list", [{ id: "ses_1" }]],
        ["an empty list", []],
        ["a text", "text"],
        ["an empty text", ""],
        ["a number", 0],
        ["a boolean", false],
    ])("returns %s as the answer itself", (_name, response) => {
        expect(unwrapSdkAnswer<unknown>(response, fallback)).toBe(response);
        expect(logged).not.toHaveBeenCalled();
    });

    test("keeps data that arrives together with an error", () => {
        const data = [1];
        expect(unwrapSdkAnswer<unknown>({ data, error: new Error("partial") }, fallback)).toBe(
            data,
        );
        expect(logged).not.toHaveBeenCalled();
    });

    test.each([
        ["with an empty data key", { data: undefined }],
        ["without a data key", {}],
    ])("gives the fallback and logs the reason for an error %s", (_name, wrapper) => {
        const error = { name: "NotFoundError", data: { message: "Session not found: ses_1" } };
        expect(unwrapSdkAnswer<unknown>({ ...wrapper, error }, fallback)).toBe(fallback);
        expect(logged).toHaveBeenCalledTimes(1);
        expect(logged.mock.calls[0]?.[0]).toContain("NotFoundError: Session not found: ses_1");
    });

    test("logs an error as one short line without secrets", () => {
        const secret = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789";
        const message = `refused\nkey ${secret} ${"long ".repeat(500)}`;
        unwrapSdkAnswer<unknown>({ error: { message } }, fallback);
        const line = String(logged.mock.calls[0]?.[0]);
        expect(line).toContain("refused key");
        expect(line).not.toContain(secret);
        expect(line).not.toContain("\n");
        expect(line.length).toBeLessThan(400);
    });

    test("does not throw on an error that has no text form", () => {
        const error: Record<string, unknown> = {};
        error.self = error;
        expect(unwrapSdkAnswer<unknown>({ error }, fallback)).toBe(fallback);
        expect(logged).toHaveBeenCalledTimes(1);
    });
});
