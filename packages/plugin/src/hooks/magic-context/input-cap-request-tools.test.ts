import { expect, test } from "bun:test";
import { inputCapRequestToolsChanged, recordInputCapRequestTools } from "./input-cap-request-tools";

const FIRST = { names: "a", descriptions: "a", schemas: "a" };
const SECOND = { names: "b", descriptions: "a", schemas: "a" };

test("tracks a session's own last served request tools", () => {
    const sessionId = "ses-input-cap-request-tools-view";
    const modelKey = "provider/model-a";

    expect(inputCapRequestToolsChanged(sessionId, modelKey, FIRST)).toBe(true);
    recordInputCapRequestTools(sessionId, modelKey, FIRST);
    expect(inputCapRequestToolsChanged(sessionId, modelKey, FIRST)).toBe(false);

    expect(inputCapRequestToolsChanged(sessionId, modelKey, SECOND)).toBe(true);
    recordInputCapRequestTools(sessionId, modelKey, SECOND);
    expect(inputCapRequestToolsChanged(sessionId, modelKey, SECOND)).toBe(false);

    // A model switch is cold even with identical tools: the previous reading
    // belongs to another provider cache.
    expect(inputCapRequestToolsChanged(sessionId, "provider/model-b", SECOND)).toBe(true);
});
