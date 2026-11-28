/// <reference types="bun-types" />

import { afterEach, describe, expect, it } from "bun:test";
import { Media } from "@opencode/ai/media";
import { Message } from "@opencode/ai/schema/messages";
import type { StoreRow } from "../store-reader";
import {
    hostMediaAsset,
    hostMediaFromEncoded,
    rememberHostMedia,
    resetHostMediaForTests,
} from "./host-media";
import { type RestoreMedia, restoreRow, unavailableAttachmentNote } from "./restore";

const MODEL = { providerID: "openai", id: "mock-model" };
const imageRow = (): StoreRow =>
    ({
        id: "msg-image",
        session_id: "ses-1",
        type: "user",
        seq: 3,
        data: {
            text: "what is in this image?",
            files: [
                {
                    mime: "image/png",
                    data: "iVBORw0KGgo=",
                    name: "pixel.png",
                    source: { type: "inline" },
                },
            ],
        },
    }) as unknown as StoreRow;

// Stand-ins for the host's classes. The host's `Asset` takes `{ source }`.
class HostAsset {
    readonly source: { mediaType: string };
    readonly mediaType: string;
    constructor(input: { source: { mediaType: string } }) {
        this.source = input.source;
        this.mediaType = input.source.mediaType;
    }
}
class HostMessage {
    constructor(readonly content: unknown[]) {}
}

afterEach(() => resetHostMediaForTests());

describe("restoreRow attachments", () => {
    // Every supported OpenCode 2 host (2.0.22 and later) needs its own asset instance in a
    // media part; the plain `{ mediaType, data }` part makes 2.3.x fail the whole request
    // before any provider call. It must never be produced, with or without a builder.
    it("never produces the plain media part: with nothing learned from the host, the attachment becomes the note", () => {
        const [message] = restoreRow(imageRow(), MODEL);
        expect(message?.content).toEqual([
            { type: "text", text: "what is in this image?" },
            { type: "text", text: unavailableAttachmentNote("pixel.png", "image/png") },
        ]);
    });

    it("rebuilds the attachment in the host's own asset class by default once a host message was seen", () => {
        // The host's own message class, as the context hook sees it in a draft without any
        // attachment: the asset is decoded through the host's message schema.
        rememberHostMedia([
            Message.make({ role: "user", content: [{ type: "text", text: "hi" }] }),
        ]);
        const part = restoreRow(imageRow(), MODEL)[0]?.content[1];
        expect(part?.media).toBeInstanceOf(Media.Asset);
        expect(part?.media).toEqual(Media.base64("iVBORw0KGgo=", "image/png"));
        expect(Object.keys(part ?? {})).toEqual(["type", "media", "filename", "metadata"]);
    });

    it("builds the part around the host's asset, in the host's own key order", () => {
        const asset = new HostAsset({ source: { mediaType: "image/png" } });
        const media: RestoreMedia = {
            asset: () => asset,
            unavailable: () => {
                throw new Error("must not fall back");
            },
        };
        const part = restoreRow(imageRow(), MODEL, media)[0]?.content[1];
        expect(part?.media).toBe(asset);
        expect(Object.keys(part ?? {})).toEqual(["type", "media", "filename", "metadata"]);
    });

    it("replaces an attachment it cannot rebuild with a note that depends only on the row, and reports it once", () => {
        const reports: unknown[] = [];
        const media: RestoreMedia = {
            asset: () =>
                "no Media.Asset seen in this process; host media schema has no union members",
            unavailable: (detail) => reports.push(detail),
        };
        const first = restoreRow(imageRow(), MODEL, media);
        const second = restoreRow(imageRow(), MODEL, media);

        expect(first).toEqual(second);
        expect(first[0]?.content).toEqual([
            { type: "text", text: "what is in this image?" },
            { type: "text", text: unavailableAttachmentNote("pixel.png", "image/png") },
        ]);
        expect(unavailableAttachmentNote("pixel.png", "image/png")).toBe(
            '[Attachment "pixel.png" (image/png) is not available in this restored history]',
        );
        expect(reports).toEqual([
            {
                rowID: "msg-image",
                name: "pixel.png",
                mediaType: "image/png",
                reason: "no Media.Asset seen in this process; host media schema has no union members",
            },
            {
                rowID: "msg-image",
                name: "pixel.png",
                mediaType: "image/png",
                reason: "no Media.Asset seen in this process; host media schema has no union members",
            },
        ]);
    });

    // OpenCode 2.3+ with `experimental.media_blob: true` stores an attachment once in its
    // blob table and keeps only `uri: "media:<sha256>"` in the row, with no `data`
    // (issue 1011). Without the bytes nothing may throw, and no media part may reach the
    // host: an asset without a payload fails every later request of the session.
    const blobRow = (mime: string, name: string): StoreRow =>
        ({
            id: "msg-blob",
            session_id: "ses-1",
            type: "user",
            seq: 4,
            data: {
                text: "see attached",
                files: [
                    {
                        mime,
                        source: { type: "inline" },
                        name,
                        uri: `media:${"e3".repeat(32)}`,
                        mention: { text: `@${name}` },
                    },
                ],
            },
        }) as unknown as StoreRow;

    /** An assistant row whose read tool returned a blob-backed image. */
    const toolRow = (): StoreRow =>
        ({
            id: "msg-tool",
            session_id: "ses-1",
            type: "assistant",
            seq: 5,
            data: {
                model: MODEL,
                content: [
                    {
                        type: "tool",
                        id: "call-1",
                        name: "read",
                        state: {
                            status: "completed",
                            input: {},
                            content: [
                                { type: "text", text: "Image read successfully" },
                                {
                                    type: "file",
                                    uri: `media:${"e3".repeat(32)}`,
                                    mime: "image/png",
                                    name: "/work/pixel.png",
                                },
                            ],
                        },
                    },
                ],
            },
        }) as unknown as StoreRow;
    it.each([
        ["image/jpeg", "contact-sheet.png"],
        ["application/pdf", "report.pdf"],
        ["text/plain", "notes.txt"],
        ["application/x-directory", "src"],
    ])("replaces a %s attachment that has no payload with the note and reports it", (mime, name) => {
        // A host asset class is known, so an asset would be built if a payload existed.
        rememberHostMedia([
            new HostMessage([
                { type: "media", media: new HostAsset({ source: { mediaType: "image/jpeg" } }) },
            ]),
        ]);
        const reports: unknown[] = [];
        const built: unknown[] = [];
        const media: RestoreMedia = {
            asset: (data, mediaType) => {
                built.push(data);
                return hostMediaAsset(data, mediaType);
            },
            unavailable: (detail) => reports.push(detail),
        };
        const [message] = restoreRow(blobRow(mime, name), MODEL, media);
        expect(message?.content).toEqual([
            { type: "text", text: "see attached" },
            { type: "text", text: unavailableAttachmentNote(name, mime) },
        ]);
        expect(built).toEqual([]);
        expect(reports).toEqual([
            {
                rowID: "msg-blob",
                name,
                mediaType: mime,
                reason: "payload is stored in the host's media blob table",
            },
        ]);
    });

    it("replaces a blob-backed attachment with the note on the default path too", () => {
        rememberHostMedia([
            Message.make({ role: "user", content: [{ type: "text", text: "hi" }] }),
        ]);
        const parts = restoreRow(blobRow("image/png", "pixel.png"), MODEL)[0]?.content;
        expect(parts?.some((part) => part.type === "media")).toBe(false);
        expect(parts?.at(-1)).toEqual({
            type: "text",
            text: unavailableAttachmentNote("pixel.png", "image/png"),
        });
    });

    // Cases the host has no answer to: the reference itself is unusable, or the store has
    // no blob table. Each becomes the note, reported, and never throws.
    it.each([
        ["a malformed hash", "media:not-a-hash", () => "unused", "malformed media blob reference"],
        [
            "a store without a blob table",
            undefined,
            () => undefined,
            "the host's store has no media blob table",
        ],
    ])("replaces the attachment with the note for %s", (_name, uri, blob, reason) => {
        rememberHostMedia([
            Message.make({ role: "user", content: [{ type: "text", text: "hi" }] }),
        ]);
        const row = blobRow("image/png", "pixel.png");
        const files = (row.data as { files: Array<{ uri: string }> }).files;
        if (uri) files[0]!.uri = uri;
        const reports: unknown[] = [];
        const media: RestoreMedia = {
            asset: hostMediaAsset,
            unavailable: (detail) => reports.push(detail),
            blob,
        };
        const [message] = restoreRow(row, MODEL, media);
        expect(message?.content.at(-1)).toEqual({
            type: "text",
            text: unavailableAttachmentNote("pixel.png", "image/png"),
        });
        expect(reports).toEqual([
            { rowID: "msg-blob", name: "pixel.png", mediaType: "image/png", reason },
        ]);
    });

    // A read that fails says nothing about whether the host has the attachment. Turned into
    // the note, it would send the note on this pass and the image on the next, changing the
    // request twice; the error instead fails the restore like any failed read of the store.
    it.each([
        "user attachment",
        "tool-result file",
    ])("lets a failing blob read of a %s propagate, with no note and no report", (kind) => {
        rememberHostMedia([
            Message.make({ role: "user", content: [{ type: "text", text: "hi" }] }),
        ]);
        const busy = Object.assign(new Error("database is locked"), { code: "SQLITE_BUSY" });
        const reports: unknown[] = [];
        const media: RestoreMedia = {
            asset: hostMediaAsset,
            unavailable: (detail) => reports.push(detail),
            blob: () => {
                throw busy;
            },
        };
        const row = kind === "user attachment" ? blobRow("image/png", "pixel.png") : toolRow();
        let thrown: unknown;
        try {
            restoreRow(row, MODEL, media);
        } catch (error) {
            thrown = error;
        }
        expect(thrown).toBe(busy);
        expect(reports).toEqual([]);
    });

    it("keeps one of two references to the same blob, as for two identical inline images", () => {
        rememberHostMedia([
            Message.make({ role: "user", content: [{ type: "text", text: "hi" }] }),
        ]);
        const row = blobRow("image/png", "pixel.png");
        const files = (row.data as { files: unknown[] }).files;
        files.push(structuredClone(files[0]));
        const reads: string[] = [];
        const media: RestoreMedia = {
            asset: hostMediaAsset,
            unavailable: () => {
                throw new Error("must not fall back");
            },
            blob: (hash) => {
                reads.push(hash);
                return "iVBORw0KGgo=";
            },
        };
        const parts = restoreRow(row, MODEL, media)[0]?.content ?? [];
        expect(parts.filter((part) => part.type === "media")).toHaveLength(1);
        expect(parts.find((part) => part.type === "media")?.media).toEqual(
            Media.base64("iVBORw0KGgo=", "image/png"),
        );
        expect(reads).toEqual(["e3".repeat(32), "e3".repeat(32)]);
    });

    it("replaces an unreadable blob-backed tool-result file with the note and reports it", () => {
        const row = toolRow();
        const reports: unknown[] = [];
        const restored = restoreRow(row, MODEL, {
            asset: hostMediaAsset,
            unavailable: (detail) => reports.push(detail),
        });
        expect(JSON.stringify(restored)).not.toContain("media:");
        expect(JSON.stringify(restored)).toContain(
            JSON.stringify({
                type: "text",
                text: unavailableAttachmentNote("/work/pixel.png", "image/png"),
            }),
        );
        expect(reports).toEqual([
            {
                rowID: "msg-tool",
                name: "/work/pixel.png",
                mediaType: "image/png",
                reason: "payload is stored in the host's media blob table",
            },
        ]);
    });

    // Tool content the host would not write (not an array, or holding a null entry) was
    // passed through before blob-backed files were read back; it must not start throwing.
    it("passes tool content of any other shape through without throwing", () => {
        const media: RestoreMedia = {
            asset: hostMediaAsset,
            unavailable: () => {},
            blob: () => "iVBORw0KGgo=",
        };
        const withContent = (content: unknown) => {
            const row = toolRow();
            const parts = (row.data as { content: Array<{ state: { content: unknown } }> }).content;
            parts[0]!.state.content = content;
            return row;
        };
        const file = { type: "file", uri: `media:${"e3".repeat(32)}`, mime: "image/png" };
        expect(() => restoreRow(withContent({ file }), MODEL, media)).not.toThrow();
        const restored = JSON.stringify(restoreRow(withContent([null, file]), MODEL, media));
        expect(restored).toContain(
            '"value":[null,{"type":"file","uri":"data:image/png;base64,iVBORw0KGgo="',
        );
    });

    // A stored attachment can carry fields Magic Context does not know. None of them may be
    // read as the outcome of the payload lookup: an image with its own `reason` field
    // rendered as an image before blob-backed attachments were read back, and still must.
    it("renders a stored attachment that has its own reason field like any other", () => {
        rememberHostMedia([
            Message.make({ role: "user", content: [{ type: "text", text: "hi" }] }),
        ]);
        const reports: unknown[] = [];
        const media: RestoreMedia = {
            asset: hostMediaAsset,
            unavailable: (detail) => reports.push(detail),
            blob: () => "iVBORw0KGgo=",
        };
        const inline = imageRow();
        (inline.data as { files: Array<Record<string, unknown>> }).files[0]!.reason = "external";
        expect(restoreRow(inline, MODEL, media)[0]?.content[1]?.media).toEqual(
            Media.base64("iVBORw0KGgo=", "image/png"),
        );
        const blob = blobRow("image/png", "pixel.png");
        (blob.data as { files: Array<Record<string, unknown>> }).files[0]!.reason = "external";
        expect(restoreRow(blob, MODEL, media)[0]?.content[1]?.media).toEqual(
            Media.base64("iVBORw0KGgo=", "image/png"),
        );
        expect(reports).toEqual([]);
    });

    // Which images in one row collapse into one: the host keeps one of two identical
    // images with the same name, description and mention. Blob-backed images are keyed by
    // their reference, which names their bytes.
    it.each([
        ["two different blobs", ["a", "b"], 2],
        ["the same blob twice", ["a", "a"], 1],
        // The host's own result for an inline image and a blob-backed image with the same
        // bytes is not known; this pins what the restore sends today (both).
        ["an inline image and a blob with the same bytes", ["inline", "a"], 2],
    ])("keeps the right images of a row: %s", (_name, kinds, expected) => {
        rememberHostMedia([
            Message.make({ role: "user", content: [{ type: "text", text: "hi" }] }),
        ]);
        const bytes = { a: "iVBORw0KGgo=", b: "R0lGODlhAQA=" };
        const hashes = { a: "aa".repeat(32), b: "bb".repeat(32) };
        const row = blobRow("image/png", "pixel.png");
        const files = (row.data as { files: Array<Record<string, unknown>> }).files;
        const template = files[0]!;
        files.splice(
            0,
            1,
            ...kinds.map((kind) =>
                kind === "inline"
                    ? { ...template, uri: undefined, data: bytes.a }
                    : { ...template, uri: `media:${hashes[kind as "a" | "b"]}` },
            ),
        );
        const media: RestoreMedia = {
            asset: hostMediaAsset,
            unavailable: () => {},
            blob: (hash) => (hash === hashes.a ? bytes.a : bytes.b),
        };
        const parts = restoreRow(row, MODEL, media)[0]?.content ?? [];
        expect(parts.filter((part) => part.type === "media")).toHaveLength(expected);
    });

    it("treats an upper-case hash as a malformed reference: the note, and nothing read", () => {
        const row = blobRow("image/png", "pixel.png");
        const files = (row.data as { files: Array<{ uri: string }> }).files;
        files[0]!.uri = `media:${"E3".repeat(32)}`;
        const reads: string[] = [];
        const reports: Array<{ reason: string }> = [];
        const media: RestoreMedia = {
            asset: hostMediaAsset,
            unavailable: (detail) => reports.push(detail),
            blob: (hash) => {
                reads.push(hash);
                return "iVBORw0KGgo=";
            },
        };
        expect(restoreRow(row, MODEL, media)[0]?.content.at(-1)).toEqual({
            type: "text",
            text: unavailableAttachmentNote("pixel.png", "image/png"),
        });
        expect(reads).toEqual([]);
        expect(reports.map((report) => report.reason)).toEqual(["malformed media blob reference"]);
    });

    it("uses inline data when a stored attachment has both data and a reference, reading nothing", () => {
        rememberHostMedia([
            Message.make({ role: "user", content: [{ type: "text", text: "hi" }] }),
        ]);
        const row = blobRow("image/png", "pixel.png");
        (row.data as { files: Array<Record<string, unknown>> }).files[0]!.data = "R0lGODlhAQA=";
        const reads: string[] = [];
        const media: RestoreMedia = {
            asset: hostMediaAsset,
            unavailable: () => {},
            blob: (hash) => {
                reads.push(hash);
                return "iVBORw0KGgo=";
            },
        };
        expect(restoreRow(row, MODEL, media)[0]?.content.at(-1)?.media).toEqual(
            Media.base64("R0lGODlhAQA=", "image/png"),
        );
        expect(reads).toEqual([]);
    });
});

describe("host media classes", () => {
    // A saved request or replay record from an earlier build can hold an asset whose bytes
    // were never read (issue 1011); rebuilt, it would fail every later request.
    it("refuses to rebuild a base64 asset that has no payload, even with the host's class known", () => {
        rememberHostMedia([
            new HostMessage([
                { type: "media", media: new HostAsset({ source: { mediaType: "image/jpeg" } }) },
            ]),
        ]);
        expect(hostMediaFromEncoded({ source: { type: "base64", mediaType: "image/jpeg" } })).toBe(
            "base64 media has no payload",
        );
        expect(hostMediaAsset(undefined as unknown as string, "image/jpeg")).toBe(
            "base64 media has no payload",
        );
        expect(hostMediaAsset("AAAA", "image/jpeg")).toBeInstanceOf(HostAsset);
    });

    it("rebuilds an asset with the class of one the host put in a draft", () => {
        rememberHostMedia([
            new HostMessage([
                { type: "media", media: new HostAsset({ source: { mediaType: "image/jpeg" } }) },
            ]),
        ]);
        const asset = hostMediaAsset("AAAA", "image/png");
        expect(asset).toBeInstanceOf(HostAsset);
        expect((asset as HostAsset).source).toEqual({
            type: "base64",
            data: "AAAA",
            mediaType: "image/png",
        });
    });

    it("reports why no asset could be built when the host's message classes show no media member", () => {
        rememberHostMedia([new HostMessage([{ type: "text", text: "hello" }])]);
        // No host asset was seen and this stand-in has no content schema, so the reason
        // names why each of the two rebuild methods failed.
        expect(hostMediaAsset("AAAA", "image/png")).toBe(
            "no Media.Asset seen in this process; no host message schema with a media member seen",
        );
    });
});

describe("host media schema decoding", () => {
    function rememberSchema(decode: unknown): void {
        class SchemaMessage extends HostMessage {
            static fields = {
                content: {
                    value: {
                        members: [
                            {
                                fields: {
                                    type: { ast: { literal: "media" } },
                                    media: { ast: { encoding: [{ transformation: { decode } }] } },
                                },
                            },
                        ],
                    },
                },
            };
        }
        rememberHostMedia([new SchemaMessage([{ type: "text", text: "hello" }])]);
    }

    function expectImageAsset(): void {
        const asset = hostMediaAsset("iVBORw0KGgo=", "image/png");
        expect(asset).toBeInstanceOf(HostAsset);
        expect((asset as HostAsset).source).toEqual({
            type: "base64",
            data: "iVBORw0KGgo=",
            mediaType: "image/png",
        });
    }

    // OpenCode 2.3 has one class per role, and its system and tool classes have no media
    // member. A draft can start with a system message (the effort message a reasoning
    // variant switch renders), and that may be the first draft a fresh process sees.
    it("finds the schema on a later message class when the draft starts with a system message that has no media member", () => {
        const textMember = { fields: { type: { ast: { literal: "text" } } } };
        const effortMember = { fields: { type: { ast: { literal: "effort" } } } };
        class SystemMessage extends HostMessage {
            static ast = { annotations: { identifier: "LLM.SystemMessage" } };
            static fields = { content: { value: { members: [textMember, effortMember] } } };
        }
        // Effect schemas can be callable: the media field schema here is a function.
        const assetSchema = Object.assign(() => undefined, {
            ast: {
                encoding: [
                    {
                        transformation: {
                            decode: {
                                _tag: "Transform",
                                transform: (encoded: { source: { mediaType: string } }) =>
                                    new HostAsset(encoded),
                            },
                        },
                    },
                ],
            },
        });
        class UserMessage extends HostMessage {
            static fields = {
                content: {
                    value: {
                        members: [
                            textMember,
                            {
                                fields: {
                                    type: { ast: { literal: "media" } },
                                    media: assetSchema,
                                },
                            },
                        ],
                    },
                },
            };
        }
        rememberHostMedia([
            new SystemMessage([{ type: "effort", effort: "high" }]),
            new UserMessage([{ type: "text", text: "hello" }]),
        ]);
        expectImageAsset();
        const part = restoreRow(imageRow(), MODEL)[0]?.content[1];
        expect(part?.type).toBe("media");
        expect(part?.media).toBeInstanceOf(HostAsset);
    });

    it("rebuilds an asset through the legacy run getter without a live image", () => {
        rememberSchema({
            run(
                input: { _tag: string; value: { source: { mediaType: string } } },
                options: unknown,
            ) {
                expect(input._tag).toBe("Some");
                expect(options).toEqual({});
                return {
                    _tag: "Success",
                    value: { _tag: "Some", value: new HostAsset(input.value) },
                };
            },
        });
        expectImageAsset();
    });

    it("rebuilds an asset through the Effect 4.0.x Transform getter without a live image", () => {
        rememberSchema({
            _tag: "Transform",
            transform: (encoded: { source: { mediaType: string } }) => new HostAsset(encoded),
        });
        expectImageAsset();
    });

    it.each([
        "TransformOptional",
        "TransformEffect",
        "Unknown",
    ])("reports the unsupported %s getter without invoking it", (tag) => {
        const unexpected = () => {
            throw new Error("unsupported getters must not run");
        };
        rememberSchema({ _tag: tag, transform: unexpected, run: unexpected });
        expect(hostMediaAsset("iVBORw0KGgo=", "image/png")).toBe(
            `no Media.Asset seen in this process; host media schema has unsupported decode transformation: ${tag}`,
        );
    });

    it.each([
        [
            "plain record",
            (encoded: { source: { mediaType: string } }) => ({ source: encoded.source }),
        ],
        [
            "copied source",
            (encoded: { source: { mediaType: string } }) =>
                new HostAsset({ source: { ...encoded.source } }),
        ],
    ])("rejects a Transform getter returning a %s", (_name, transform) => {
        rememberSchema({ _tag: "Transform", transform });
        expect(hostMediaAsset("iVBORw0KGgo=", "image/png")).toBe(
            "no Media.Asset seen in this process; host media schema decode did not return an asset",
        );
    });
});
