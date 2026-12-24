import { afterEach, beforeEach, expect, type Mock, spyOn, test } from "bun:test";
import type { PluginContext } from "../../../plugin/types";
import * as logger from "../../../shared/logger";
import { readFailedChildMessages } from "./failed-invocation-evidence";

let logged: Mock<typeof logger.log>;
beforeEach(() => {
    logged = spyOn(logger, "log").mockImplementation(() => {});
});
afterEach(() => logged.mockRestore());

function read(response: unknown): Promise<unknown[] | undefined> {
    const client = { session: { messages: async () => response } };
    return readFailedChildMessages(client as unknown as PluginContext["client"], "ses_1", "/dir");
}

test("a refused read counts as no evidence, not as a child without messages", async () => {
    expect(await read({ data: undefined, error: { message: "not found" } })).toBeUndefined();
    expect(await read({ data: undefined })).toBeUndefined();
    expect(await read({ data: [] })).toEqual([]);
    expect(await read([{ info: {} }])).toEqual([{ info: {} }]);
});
