import { expect, spyOn, test } from "bun:test";
import { Hash } from "node:crypto";
import { loadPersistedLkgSlot } from "../../hooks/magic-context/lkg-persist";
import { getInMemorySlot } from "../../hooks/magic-context/lkg-slot";
import { drainLastGoodSaves, oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import { projectImageBudget } from "./image-budget";
import type { V2Message } from "./types";

const model = "picture-work-model";
const limit = { context: 1_000_000 };
const UNITS = 90_000;

function picture(seed: string): string {
    let text = "";
    for (let block = 0; text.length < UNITS; block++)
        text += new Bun.CryptoHasher("sha512").update(`${seed}:${block}`).digest("hex");
    return `data:image/png;base64,iVBORw0KGgoA${text.slice(0, UNITS)}`;
}
/** The same length, and one different character far inside. */
const replaced = (uri: string, character: string) =>
    `${uri.slice(0, 5000)}${character}${uri.slice(5001)}`;

async function pictureChat(seed: number, pictures: string[]) {
    const f = await oc2ContextFixture(seed, {
        area: "picture-work",
        appVersion: "2.6.7",
        model,
        limit,
        instructions: false,
        temporal: false,
        listModels: () => [
            {
                id: model,
                modelID: model,
                providerID: "openai",
                package: "@opencode/ai/providers/openai",
                limit,
                capabilities: { input: ["text", "image"] },
            },
        ],
    });
    const step = (name: string, content: unknown[]) => ({
        content: [
            { type: "text", text: `step ${name}` },
            {
                type: "tool",
                id: `call-${name}`,
                name: "read",
                state: { status: "completed", input: { filePath: name }, content },
            },
        ],
    });
    const file = (uri: string) => ({ type: "file", mime: "image/png", name: "p.png", uri });
    const ids = pictures.map((uri, index) =>
        f.respondStored(step(`picture-${index}`, [file(uri)])),
    );
    let texts = 0;
    return {
        f,
        text: () => f.respondStored(step(`text-${texts}`, [{ type: "text", text: `t${texts++}` }])),
        replace(index: number, uri: string) {
            const row = f.rows.find((candidate) => candidate.id === ids[index]);
            if (!row) throw new Error("The fixture lost a row");
            row.stored = step(`picture-${index}`, [file(uri)]);
        },
        async pass(editInput?: () => void) {
            const pass = await f.pass(editInput);
            await drainLastGoodSaves();
            return pass;
        },
    };
}

test("a request that sends the same pictures again does not read or copy them again", async () => {
    const pictures = [picture("a"), picture("b"), picture("c")];
    const chat = await pictureChat(17801, pictures);
    try {
        for (let request = 0; request < 3; request++) {
            chat.text();
            await chat.pass();
        }
        chat.text();
        /** One picture, or the row that holds it. The text of the saved request is longer. */
        const onePicture = (value: unknown) =>
            typeof value === "string" && value.length >= UNITS && value.length < 2 * UNITS;
        const holdsPicture = (value: unknown) => typeof value === "string" && value.length >= UNITS;
        const spies = {
            regex: spyOn(RegExp.prototype, "test"),
            sha256: spyOn(Hash.prototype, "update"),
            xxHash3: spyOn(Bun.hash, "xxHash3"),
            wyhash: spyOn(Bun.hash, "wyhash"),
            parse: spyOn(JSON, "parse"),
            stringify: spyOn(JSON, "stringify"),
        };
        const work: Record<string, number> = {};
        let bytes = "";
        try {
            // The fixture calls this immediately before the context hook.
            const start = () => {
                for (const spy of Object.values(spies)) spy.mockClear();
            };
            bytes = (await chat.pass(start)).bytes;
            for (const [name, spy] of Object.entries(spies))
                work[name] = spy.mock.calls.filter(
                    ([value], index) =>
                        (name === "parse" ? holdsPicture : onePicture)(value) &&
                        // The test for the start of a data URI reads only that start.
                        !(name === "regex" && String(spy.mock.contexts[index]).includes("base64,")),
                ).length;
            work.stringify = spies.stringify.mock.results.filter(({ value }) =>
                holdsPicture(value),
            ).length;
        } finally {
            for (const spy of Object.values(spies)) spy.mockRestore();
        }
        for (const uri of pictures) expect(bytes).toContain(uri);
        // The one JSON text is the fixture's own, made after the hook.
        expect(work).toEqual({
            regex: 0,
            sha256: 0,
            xxHash3: 0,
            wyhash: 0,
            parse: 0,
            stringify: 1,
        });
    } finally {
        await chat.f.cleanup();
    }
}, 60_000);

test("a picture replaced under the same message id is served and saved as the new picture", async () => {
    const before = picture("before");
    const after = replaced(before, "+");
    const chat = await pictureChat(17802, [before]);
    try {
        chat.text();
        await chat.pass();
        expect(getInMemorySlot(chat.f.session)?.jsonPrefix).toContain(before);
        chat.replace(0, after);
        chat.text();
        expect((await chat.pass()).bytes).toContain(after);
        for (const saved of [
            getInMemorySlot(chat.f.session),
            loadPersistedLkgSlot(chat.f.db, chat.f.session),
        ]) {
            expect(saved?.jsonPrefix).toContain(after);
            expect(saved?.jsonPrefix).not.toContain(before);
        }
    } finally {
        await chat.f.cleanup();
    }
}, 60_000);

test("the saved request is the usual JSON, and the request after a restart has the same bytes", async () => {
    const pictures = [picture("restart 1"), picture("restart 2")];
    const chat = await pictureChat(17803, pictures);
    try {
        for (let request = 0; request < 3; request++) {
            chat.text();
            await chat.pass();
        }
        const served = await chat.pass();
        const saved = getInMemorySlot(chat.f.session)?.jsonPrefix;
        if (!saved) throw new Error("The request was not saved");
        expect(JSON.stringify(JSON.parse(saved)) === saved).toBe(true);
        for (const uri of pictures) expect(saved).toContain(uri);
        expect(loadPersistedLkgSlot(chat.f.db, chat.f.session)?.jsonPrefix === saved).toBe(true);
        await chat.f.restart();
        expect((await chat.pass()).bytes === served.bytes).toBe(true);
    } finally {
        await chat.f.cleanup();
    }
}, 60_000);

test("the check of a picture is kept only for the text that was checked", () => {
    const valid = picture("check");
    const invalid = replaced(valid, "!");
    const refused = (item: Record<string, unknown>) => {
        const input: V2Message[] = [
            {
                role: "tool",
                content: [{ type: "tool-result", result: { type: "content", value: [item] } }],
            },
        ];
        const sizing = { runtimeProvider: "openai", imageInput: true };
        return JSON.stringify(projectImageBudget(input, sizing, "2.6.7").messages).includes(
            "not valid base64",
        );
    };
    const file = (uri: string) => ({ type: "file", mime: "image/png", uri });
    for (let first = 1; first <= 6; first++) {
        // Another pair of texts in each round, so that no round uses a kept check.
        const good = replaced(valid, String(first));
        const bad = `${invalid.slice(0, -1)}${first}`;
        let reads = 0;
        const item = Object.defineProperty({ type: "file", mime: "image/png" }, "uri", {
            enumerable: true,
            get: () => (++reads <= first ? good : bad),
        });
        refused(item);
        for (let request = 0; request < 2; request++) {
            expect(refused(file(good))).toBe(false);
            expect(refused(file(bad))).toBe(true);
        }
    }
});
