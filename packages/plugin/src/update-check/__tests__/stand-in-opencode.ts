/**
 * Stands in for the `opencode` program. It does what OpenCode 1.18.30 does for
 * `opencode plugin <package>@<version> --global --force`, without the install:
 * see `packages/opencode/src/plugin/install.ts` in OpenCode.
 *
 * MC_STANDIN_RECORD  file that gets one JSON line with the arguments of each run
 * MC_STANDIN_WAIT    file to wait for before doing anything
 * MC_STANDIN_MODE    see the switch at the end
 */
import { spawn } from "node:child_process";
import { appendFileSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { applyEdits, modify, parse } from "jsonc-parser/lib/esm/main.js";

const args = process.argv.slice(2);
const mode = process.env.MC_STANDIN_MODE ?? "work";
const configDir = join(
    process.env.XDG_CONFIG_HOME || join(process.env.HOME || homedir(), ".config"),
    "opencode",
);

function patchSide(name: "opencode" | "tui", spec: string): void {
    const packageName = spec.slice(0, spec.lastIndexOf("@"));
    const files = [join(configDir, `${name}.json`), join(configDir, `${name}.jsonc`)];
    const file = files.find((path) => existsSync(path)) ?? files[0]!;
    let text = existsSync(file) ? readFileSync(file, "utf8") : "{}";
    const set = (path: (string | number)[], value: unknown, isArrayInsertion = false) => {
        const formattingOptions = { tabSize: 2, insertSpaces: true };
        text = applyEdits(text, modify(text, path, value, { formattingOptions, isArrayInsertion }));
    };
    const list = parse(text, [], { allowTrailingComma: true })?.plugin as unknown[] | undefined;
    const specOf = (item: unknown) => String(Array.isArray(item) ? item[0] : item);
    const own = (list ?? []).flatMap((item, index) =>
        specOf(item) === packageName || specOf(item).startsWith(`${packageName}@`) ? [index] : [],
    );
    const first = own[0];
    if (!list) set(["plugin"], [spec]);
    else if (first === undefined) set(["plugin", list.length], spec, true);
    else {
        set(Array.isArray(list[first]) ? ["plugin", first, 0] : ["plugin", first], spec);
        for (const index of own.slice(1).reverse()) set(["plugin", index], undefined);
    }
    writeFileSync(file, text);
}

function patchBoth(): void {
    if (args[0] !== "plugin" || !args.includes("--global") || !args.includes("--force")) {
        process.exit(64);
    }
    patchSide("opencode", args[1]!);
    patchSide("tui", args[1]!);
}

function hang(): void {
    setInterval(() => {}, 1000);
}

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

appendFileSync(process.env.MC_STANDIN_RECORD!, `${JSON.stringify(args)}\n`);
while (process.env.MC_STANDIN_WAIT && !existsSync(process.env.MC_STANDIN_WAIT)) await sleep(20);

switch (mode) {
    case "work":
        patchBoth();
        break;
    case "fail":
        process.exit(1);
        break;
    case "work-then-fail":
        patchBoth();
        process.exit(1);
        break;
    case "server-only":
        patchSide("opencode", args[1]!);
        break;
    case "hang":
        hang();
        break;
    case "work-then-hang":
        patchBoth();
        hang();
        break;
    case "ignore-term":
        process.on("SIGTERM", () => {});
        patchBoth();
        hang();
        break;
    case "write-after-term":
        process.on("SIGTERM", async () => {
            await sleep(300);
            patchBoth();
            appendFileSync(process.env.MC_STANDIN_RECORD!, '["written"]\n');
            process.exit(0);
        });
        appendFileSync(process.env.MC_STANDIN_RECORD!, '["ready"]\n');
        hang();
        break;
    case "late-grandchild":
        // The npm package starts the real program as a child of a small script.
        spawn(process.execPath, [import.meta.path, ...args], {
            stdio: "ignore",
            windowsHide: true,
            env: { ...process.env, MC_STANDIN_MODE: "work-late" },
        });
        hang();
        break;
    case "work-late":
        await sleep(1000);
        patchBoth();
        break;
    default:
        process.exit(65);
}
