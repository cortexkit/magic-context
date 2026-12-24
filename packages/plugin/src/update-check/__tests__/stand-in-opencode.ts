/**
 * Stands in for the `opencode` program. For `opencode plugin <package>@<version>
 * --global --force` it leaves behind what OpenCode 1.18.31 does, without asking
 * a registry: a package folder, and an entry in the global settings. See
 * `packages/core/src/npm.ts` and `packages/opencode/src/plugin/install.ts` there.
 *
 * MC_STANDIN_RECORD  file that gets one JSON line about each run
 * MC_STANDIN_WAIT    file to wait for before doing anything
 * MC_STANDIN_MODE    see the switch at the end
 */
import { spawn } from "node:child_process";
import {
    appendFileSync,
    existsSync,
    mkdirSync,
    readdirSync,
    statSync,
    writeFileSync,
} from "node:fs";
import { join } from "node:path";

const args = process.argv.slice(2);
const mode = process.env.MC_STANDIN_MODE ?? "work";
const configHome = process.env.XDG_CONFIG_HOME!;
const packageName = args[1]?.slice(0, args[1].lastIndexOf("@")) ?? "";
const modules = join(process.env.XDG_CACHE_HOME!, "opencode", "packages", args[1]!, "node_modules");

function installHalf(): void {
    mkdirSync(join(modules, packageName), { recursive: true });
}

function install(): void {
    // The real command takes any existing folder as installed.
    if (!existsSync(join(modules, packageName))) {
        installHalf();
        writeFileSync(join(modules, ".package-lock.json"), "{}");
    }
    mkdirSync(join(configHome, "opencode"), { recursive: true });
    for (const name of ["opencode.json", "tui.json"]) {
        writeFileSync(
            join(configHome, "opencode", name),
            JSON.stringify({ plugin: [args[1]], written: "by the command" }),
        );
    }
}

function hang(): void {
    setInterval(() => {}, 1000);
}

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

appendFileSync(
    process.env.MC_STANDIN_RECORD!,
    `${JSON.stringify({
        args,
        cwd: process.cwd(),
        configHome,
        configHomeEntries: readdirSync(configHome),
        configHomeMode: statSync(configHome).mode & 0o777,
        variables: Object.fromEntries(
            Object.entries(process.env).filter(([name]) => name.startsWith("OPENCODE")),
        ),
    })}\n`,
);
while (process.env.MC_STANDIN_WAIT && !existsSync(process.env.MC_STANDIN_WAIT)) await sleep(20);

switch (mode) {
    case "work":
        install();
        break;
    case "fail":
        process.exit(1);
        break;
    case "half":
        installHalf();
        break;
    case "half-then-fail":
        installHalf();
        process.exit(1);
        break;
    case "half-then-hang":
        installHalf();
        hang();
        break;
    case "ignore-term":
        process.on("SIGTERM", () => {});
        installHalf();
        hang();
        break;
    case "late-grandchild":
        // The npm package starts the real program as a child of a small script.
        spawn(process.execPath, [import.meta.path, ...args], {
            stdio: "ignore",
            windowsHide: true,
            env: { ...process.env, MC_STANDIN_MODE: "late" },
        });
        hang();
        break;
    case "late":
        await sleep(1000);
        install();
        break;
    default:
        process.exit(65);
}
