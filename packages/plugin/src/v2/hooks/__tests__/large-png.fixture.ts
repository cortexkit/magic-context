import { crc32, deflateSync } from "node:zlib";

function chunk(type: string, data: Buffer): Buffer {
    const body = Buffer.concat([Buffer.from(type), data]);
    const size = Buffer.alloc(4);
    size.writeUInt32BE(data.length);
    const checksum = Buffer.alloc(4);
    checksum.writeUInt32BE(crc32(body));
    return Buffer.concat([size, body, checksum]);
}

/** An uncompressed 2048×2048 RGB PNG: just over 16 MiB in OpenCode's base64 units. */
export function largePngBase64(firstPixel = 0): string {
    const size = 2048;
    const header = Buffer.alloc(13);
    header.writeUInt32BE(size, 0);
    header.writeUInt32BE(size, 4);
    header[8] = 8; // Eight bits per channel.
    header[9] = 2; // RGB.
    const pixels = Buffer.alloc(size * (size * 3 + 1));
    pixels[1] = firstPixel;
    return Buffer.concat([
        Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
        chunk("IHDR", header),
        chunk("IDAT", deflateSync(pixels, { level: 0 })),
        chunk("IEND", Buffer.alloc(0)),
    ]).toString("base64");
}
