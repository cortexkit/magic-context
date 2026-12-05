import { spyOn } from "bun:test";
import { ChildProcess } from "node:child_process";
import { Worker } from "node:worker_threads";

type Handle = Worker | ChildProcess;
type Message = { control?: string; probe?: string; busy?: boolean };

export const hostTurn = () => new Promise<void>((resolve) => setImmediate(resolve));

export function track<T>(promise: Promise<T>) {
    let settled = false;
    void promise.then(
        () => {
            settled = true;
        },
        () => {
            settled = true;
        },
    );
    return { promise, settled: () => settled };
}

export function observeEmbeddingOwners() {
    const owners: ReturnType<typeof observeOwner>[] = [];
    const handles = new Set<Handle>();
    // The client refs the owner before sending its first request, so the observer
    // can subscribe before any reply, even for the separate-process transport.
    function capture(handle: Handle) {
        if (handles.has(handle)) return;
        handles.add(handle);
        owners.push(observeOwner(handle));
    }
    const threadRef = Worker.prototype.ref;
    const childRef = ChildProcess.prototype.ref;
    const refOps: string[] = [];
    const thread = spyOn(Worker.prototype, "ref").mockImplementation(function (this: Worker) {
        refOps.push("ref");
        capture(this);
        return threadRef.call(this);
    });
    const child = spyOn(ChildProcess.prototype, "ref").mockImplementation(function (
        this: ChildProcess,
    ) {
        refOps.push("ref");
        capture(this);
        return childRef.call(this);
    });
    const originalTerminate = Worker.prototype.terminate;
    const originalKill = ChildProcess.prototype.kill;
    const threadUnref = Worker.prototype.unref;
    const childUnref = ChildProcess.prototype.unref;
    const unrefThread = spyOn(Worker.prototype, "unref").mockImplementation(function (
        this: Worker,
    ) {
        refOps.push("unref");
        return threadUnref.call(this);
    });
    const unrefChild = spyOn(ChildProcess.prototype, "unref").mockImplementation(function (
        this: ChildProcess,
    ) {
        refOps.push("unref");
        return childUnref.call(this);
    });
    return {
        refOps,
        owner(index = 0) {
            const owner = owners[index];
            if (!owner) throw new Error(`expected embedding owner ${index + 1}`);
            return owner;
        },
        async cleanup() {
            thread.mockRestore();
            child.mockRestore();
            unrefThread.mockRestore();
            unrefChild.mockRestore();
            for (const owner of owners) {
                if (owner.exited()) continue;
                if (owner.handle instanceof Worker) await originalTerminate.call(owner.handle);
                else originalKill.call(owner.handle, "SIGKILL");
            }
            await Promise.all(owners.map((owner) => owner.exit));
        },
    };
}

function observeOwner(handle: Handle) {
    const exit = track(new Promise<void>((resolve) => handle.once("exit", () => resolve())));
    const messages = new Map<string, ReturnType<typeof Promise.withResolvers<Message>>>();
    const notice = (name: string) => {
        let event = messages.get(name);
        if (!event) {
            event = Promise.withResolvers<Message>();
            messages.set(name, event);
        }
        return event;
    };
    handle.on("message", (message: Message) => {
        const key = message.probe ?? message.control;
        if (key) notice(key).resolve(message);
    });
    return {
        handle,
        exited: exit.settled,
        exit: exit.promise,
        waitFor(name: string) {
            return Promise.race([
                notice(name).promise,
                exit.promise.then(() => {
                    throw new Error(`embedding owner exited before ${name}`);
                }),
            ]);
        },
        release(fixture: "finish-inference" | "exit") {
            if (handle instanceof Worker) handle.postMessage({ fixture });
            else handle.send({ fixture });
        },
    };
}
