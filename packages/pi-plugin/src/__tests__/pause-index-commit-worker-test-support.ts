import { Database } from "bun:sqlite";
import { workerData } from "node:worker_threads";

const gate = new Int32Array(workerData.commitGate as SharedArrayBuffer);
const exec = Database.prototype.exec;
Database.prototype.exec = function (sql, ...args) {
	if (sql === "COMMIT" && this.inTransaction) {
		Atomics.store(gate, 0, 1);
		Atomics.notify(gate, 0);
		if (Atomics.wait(gate, 1, 0, 10_000) === "timed-out")
			throw new Error("Indexer fixture never released COMMIT");
	}
	return exec.call(this, sql, ...args);
};

await import(
	"@magic-context/core/hooks/magic-context/raw-ordinal-warmup-worker"
);
