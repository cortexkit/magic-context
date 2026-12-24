import { expect, test } from "bun:test";
import { recoverSchemaConfig } from "./recover-schema-config";
import { MagicContextConfigSchema } from "./schema/magic-context";

test("a load that ends with all defaults names every setting whose loss makes it untrusted", () => {
    // An error about a setting that the file doesn't have can't be repaired by
    // leaving that setting out.
    const { error } = MagicContextConfigSchema.safeParse({ memory: 3 });
    const failed = { success: false, error } as ReturnType<
        typeof MagicContextConfigSchema.safeParse
    >;
    const keys: string[] = [];
    const paths: string[] = [];
    const { config, warnings } = recoverSchemaConfig({ enabled: false }, failed, keys, paths);
    expect(config).toEqual(MagicContextConfigSchema.parse({}));
    expect(warnings).toEqual(["Config recovery failed, using all defaults."]);
    expect(keys).toEqual([]);
    expect(paths).toEqual([
        "embedding",
        "memory",
        "subc",
        "shadow_embedding",
        "allow_home_project",
    ]);
});
