import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";

const root = join(import.meta.dir, "../../../..");
const formsDir = join(root, ".github/ISSUE_TEMPLATE");

interface IssueForm {
    labels?: string[];
    body: { type: string; attributes: { label?: string; render?: string } }[];
}

function readForm(name: string): IssueForm {
    return Bun.YAML.parse(readFileSync(join(formsDir, name), "utf8")) as IssueForm;
}

/** Every form name in a "new issue" link, with the file that holds the link. */
function linkedForms(): { file: string; form: string }[] {
    const sources = join(root, "packages/cli/src");
    const files = [
        join(formsDir, "config.yml"),
        ...readdirSync(sources, { recursive: true, encoding: "utf8" })
            .filter((name) => name.endsWith(".ts") && !name.endsWith(".test.ts"))
            .map((name) => join(sources, name)),
    ];
    return files.flatMap((file) =>
        [...readFileSync(file, "utf8").matchAll(/issues\/new\?\S*?\btemplate=([\w.-]+)/g)].map(
            ([, form]) => ({ file, form: form ?? "" }),
        ),
    );
}

describe("GitHub issue forms", () => {
    test("every form that a link opens exists", () => {
        const links = linkedForms();
        // Blank issues are switched off, so a link to a missing form leads nowhere.
        expect(links.map(({ form }) => form).sort()).toEqual([
            "bug_report.yml",
            "feature_request.yml",
        ]);
        const forms = readdirSync(formsDir);
        expect(links.filter(({ form }) => !forms.includes(form))).toEqual([]);
    });

    test("the bug form has a Diagnostics field that accepts a dragged file", () => {
        const field = readForm("bug_report.yml").body.find(
            ({ attributes }) => attributes.label === "Diagnostics",
        );
        expect(field?.type).toBe("textarea");
        // GitHub takes no attachments in a field that it renders as a code block.
        expect(field?.attributes.render).toBeUndefined();
    });

    test("a form never sets the label that only a maintainer may give", () => {
        for (const name of ["bug_report.yml", "feature_request.yml"]) {
            expect(readForm(name).labels).not.toContain("design-approved");
        }
    });
});
