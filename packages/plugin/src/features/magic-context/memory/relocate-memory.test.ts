import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { Database } from "../../../shared/sqlite";
import { closeQuietly } from "../../../shared/sqlite-helpers";
import { runMigrations } from "../migrations";
import { initializeDatabase } from "../storage-db";
import { copyMemoriesToProject, moveMemoriesToProject } from "./relocate-memory";

const FROM = "git:from";
const TO = "git:to";
const NOW = 1_000;

type State = Record<string, string | number | null>;

describe("moving a memory to a project that already holds its text", () => {
    let db: Database;

    beforeEach(() => {
        db = new Database(":memory:");
        initializeDatabase(db);
        runMigrations(db);
        db.exec("PRAGMA foreign_keys=ON");
    });
    afterEach(() => closeQuietly(db));

    function insert(project: string, state: State = {}): number {
        const row: State = {
            project_path: project,
            category: "CONSTRAINTS",
            content: "same text",
            normalized_hash: "same",
            first_seen_at: 1,
            created_at: 1,
            updated_at: 1,
            last_seen_at: 1,
            ...state,
        };
        const columns = Object.keys(row);
        return Number(
            db
                .prepare(
                    `INSERT INTO memories (${columns.join(", ")}) VALUES (${columns.map(() => "?").join(", ")})`,
                )
                .run(...Object.values(row)).lastInsertRowid,
        );
    }

    const read = (id: number) =>
        db.prepare("SELECT * FROM memories WHERE id = ?").get(id) as State | null;
    const files = (id: number) =>
        (
            db
                .prepare("SELECT file_path FROM memory_verifications WHERE memory_id = ?")
                .all(id) as Array<{ file_path: string }>
        ).map((row) => row.file_path);
    const addFile = (id: number, path: string) =>
        db
            .prepare(
                "INSERT INTO memory_verifications (memory_id, file_path, verified_at) VALUES (?, ?, 5)",
            )
            .run(id, path);
    const addVector = (id: number) =>
        db
            .prepare(
                "INSERT INTO memory_embeddings (memory_id, embedding, model_id) VALUES (?, ?, 'm')",
            )
            .run(id, new Uint8Array([1]));
    const vectors = (id: number) =>
        db.prepare("SELECT model_id FROM memory_embeddings WHERE memory_id = ?").all(id).length;

    const LIVE: State = {
        status: "permanent",
        expires_at: null,
        importance: 85,
        scope: "project",
        shareable: 0,
        classified_at: 700,
        verification_status: "verified",
        verified_at: 800,
        source_session_id: "ses-live",
        source_type: "agent",
        superseded_by_memory_id: null,
        metadata_json: '{"note":"live"}',
    };
    const OLD: State = {
        importance: 20,
        scope: "universe",
        shareable: 1,
        classified_at: 100,
        verification_status: "stale",
        verified_at: 50,
        source_session_id: "ses-old",
        source_type: "historian",
        metadata_json: '{"archive_reason":"outdated"}',
    };

    for (const [name, dead] of [
        ["archived", { status: "archived" }],
        ["superseded", { status: "archived", superseded_by_memory_id: 999 }],
        ["expired", { status: "active", expires_at: NOW }],
    ] as Array<[string, State]>) {
        test(`move: a target that is ${name} takes over the live memory's state`, () => {
            const source = insert(FROM, { ...LIVE, seen_count: 2 });
            const target = insert(TO, { ...OLD, ...dead, seen_count: 7 });
            addVector(source);
            addFile(source, "src/live.ts");
            addFile(target, "src/old.ts");

            expect(moveMemoriesToProject(db, [source], FROM, TO, NOW)).toEqual({
                relocated: 0,
                merged: 1,
                skipped: 0,
            });
            expect(read(source) ?? null).toBeNull();
            expect(read(target)).toMatchObject({ ...LIVE, seen_count: 7, updated_at: NOW });
            expect(files(target)).toEqual(["src/live.ts"]);
            expect(vectors(target)).toBe(1);
        });

        test(`copy: a target that is ${name} takes over the live memory's state`, () => {
            const source = insert(FROM, LIVE);
            const target = insert(TO, { ...OLD, ...dead });
            addVector(source);
            addFile(source, "src/live.ts");
            addFile(target, "src/old.ts");
            const before = read(source);

            expect(copyMemoriesToProject(db, [source], TO, NOW)).toEqual({
                relocated: 0,
                merged: 1,
                skipped: 0,
            });
            expect(read(source)).toEqual(before);
            expect(read(target)).toMatchObject({ ...LIVE, updated_at: NOW });
            expect(files(source)).toEqual(["src/live.ts"]);
            // No files means that the next run maps the memory in its new project.
            expect(files(target)).toEqual([]);
            expect(vectors(source)).toBe(1);
            expect(vectors(target)).toBe(1);
        });
    }

    test("a memory that isn't live leaves the target as it is", () => {
        for (const dead of [{ status: "archived" }, { status: "active", expires_at: NOW }]) {
            const source = insert(FROM, { ...LIVE, ...dead });
            const target = insert(TO, { ...OLD, status: "archived" });
            const before = read(target);
            expect(copyMemoriesToProject(db, [source], TO, NOW).skipped).toBe(1);
            expect(moveMemoriesToProject(db, [source], FROM, TO, NOW).merged).toBe(1);
            expect(read(target)).toEqual(before);
            db.exec("DELETE FROM memories");
        }
    });

    describe("both live", () => {
        for (const [name, source, target, expected] of [
            [
                "permanent, more important and without an end at the source",
                { status: "permanent", importance: 80, expires_at: null },
                { status: "active", importance: 40, expires_at: 5_000 },
                { status: "permanent", importance: 80, expires_at: null },
            ],
            [
                "permanent, more important and without an end at the target",
                { status: "active", importance: 40, expires_at: 5_000 },
                { status: "permanent", importance: 80, expires_at: null },
                { status: "permanent", importance: 80, expires_at: null },
            ],
            [
                "a later end at the source",
                { expires_at: 9_000 },
                { expires_at: 5_000 },
                { expires_at: 9_000 },
            ],
            [
                "a later end at the target",
                { expires_at: 5_000 },
                { expires_at: 9_000 },
                { expires_at: 9_000 },
            ],
            // Nobody rated the target, so it has the middle importance.
            [
                "a low rating against none",
                { importance: 30 },
                { importance: null },
                { importance: null },
            ],
        ] as Array<[string, State, State, State]>) {
            test(`the target keeps the stronger of the two: ${name}`, () => {
                for (const action of ["move", "copy"]) {
                    const sourceId = insert(FROM, source);
                    const targetId = insert(TO, {
                        source_session_id: "ses-target",
                        verification_status: "verified",
                        ...target,
                    });
                    addFile(targetId, "src/target.ts");
                    if (action === "move") {
                        moveMemoriesToProject(db, [sourceId], FROM, TO, NOW);
                    } else copyMemoriesToProject(db, [sourceId], TO, NOW);
                    expect(read(targetId), action).toMatchObject({
                        ...expected,
                        source_session_id: "ses-target",
                        verification_status: "verified",
                    });
                    expect(files(targetId)).toEqual(["src/target.ts"]);
                    db.exec("DELETE FROM memories");
                }
            });
        }

        test("a copy that gives the target nothing is skipped and changes nothing", () => {
            const source = insert(FROM, { importance: 40 });
            const target = insert(TO, { importance: 60 });
            const before = read(target);
            expect(copyMemoriesToProject(db, [source], TO, NOW)).toEqual({
                relocated: 0,
                merged: 0,
                skipped: 1,
            });
            expect(read(target)).toEqual(before);
        });
    });
});
