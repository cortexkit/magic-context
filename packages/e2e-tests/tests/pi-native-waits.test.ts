import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { realpathSync } from "node:fs";
import { startGatedSqliteWriteLocker } from "../../plugin/src/shared/sqlite-write-locker-test-support";
import { PiTestHarness } from "../src/pi-harness";

// The holder must live outside Pi so native SQLite waiting cannot delay release.
test("real Pi turns replay managed bytes or refuse while the writer lock is held", async () => {
  const h = await PiTestHarness.create({ host: "pi" });
  let holder: Awaited<ReturnType<typeof startGatedSqliteWriteLocker>> | undefined;
  try {
    await h.sendPrompt("Warm the managed request before writer contention.");
    const before = h.requests().length;
    expect(before).toBeGreaterThan(0);
    const opened = execFileSync("lsof", ["-Fn", "-p", String(h.hostPid)], { encoding: "utf8" });
    const dbPaths = opened.split("\n").filter((line) => /^n\/.*\.db(?:-wal|-shm)?$/.test(line)).map((line) => line.slice(1));
    const dataRoot = realpathSync(h.dataDir);
    expect(dbPaths).toContain(realpathSync(h.contextDbPath()));
    expect(dbPaths.every((path) => path.startsWith(`${dataRoot}/`))).toBe(true);
    console.log(`Pi held-writer lsof pid=${h.hostPid} databases=${JSON.stringify(dbPaths)}`);

    holder = await startGatedSqliteWriteLocker(h.contextDbPath());
    const marker = "writer-locked-turn-770";
    // The turn must settle on its own; only the test can release the writer.
    const result = await Promise.race([
      h.sendPrompt(marker),
      holder.exited.then((code) => { throw new Error(`Writer exited during the contended turn: ${code}`); }),
    ]);
    const requests = h.requests().slice(before);
    if (requests.length) {
      const serialized = JSON.stringify(requests);
      expect(serialized).toContain(marker);
      expect(serialized).toContain("§");
    } else {
      expect(result.stdout + result.stderr + JSON.stringify(await h.getMessages())).toMatch(/Magic Context.*(not safely prepare|storage is busy)/);
    }
    console.log(`real Pi held-writer: requests=${requests.length} outcome=${requests.length ? "managed replay" : "refusal"}`);
    holder.release();
    expect(await holder.exited).toBe(0);
  } finally {
    if (holder) { holder.release(); await holder.exited; }
    await h.dispose();
  }
}, 420_000);
