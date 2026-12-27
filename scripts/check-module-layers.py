#!/usr/bin/env python3
"""Check the direction of crate-root dependencies in mc-module's library."""

import argparse
import json
import re
import sys
from bisect import bisect_right
from pathlib import Path

from rust_source import tokens

AREAS = ("base", "db", "ports", "rest")
ROOT = Path(__file__).resolve().parents[1] / "crates" / "mc-module"
PAIRS = {"(": ")", "[": "]", "{": "}"}


class Source:
    def __init__(self, path, source_root):
        self.path = path
        self.source_root = source_root
        self.source = path.read_text(encoding="utf-8")
        self.tokens = tokens(self.source)
        self.words = [token.text for token in self.tokens]
        self.newlines = [i for i, char in enumerate(self.source) if char == "\n"]
        self.close = {}
        stack = []
        for i, word in enumerate(self.words):
            if word in PAIRS:
                stack.append(i)
            elif word in PAIRS.values():
                if not stack or PAIRS[self.words[stack[-1]]] != word:
                    raise ValueError(f"{self.site(i)}: unmatched {word}")
                self.close[stack.pop()] = i
        if stack:
            raise ValueError(f"{self.site(stack[-1])}: unclosed {self.words[stack[-1]]}")

    def site(self, i):
        line = bisect_right(self.newlines, self.tokens[i].start) + 1
        return f"{self.path}:{line}"

    def word(self, i):
        return self.words[i] if i < len(self.words) else ""

    def cfg_values(self, begin, end):
        """Possible cfg values in a non-test build, across platforms and features."""
        if self.words[begin:end] == ["test"]:
            return {False}
        op = self.word(begin)
        if op not in ("all", "any", "not") or self.word(begin + 1) != "(":
            return {False, True}
        args = [self.cfg_values(a, b) for a, b in self.comma_items(begin + 2, end - 1)]
        if op == "not":
            return {not value for value in args[0]}
        combine = all if op == "all" else any
        return {combine(False not in values for values in args),
                combine(True in values for values in args)}

    def comma_items(self, begin, end):
        start = i = begin
        while i < end:
            if self.words[i] == ",":
                yield start, i
                start = i + 1
            i = self.close.get(i, i) + 1
        if start < end:
            yield start, end

    def attrs(self, begin, inner=False):
        """Return the end, whether this can build outside tests, and any #[path]."""
        pfx = ["#", "!", "["] if inner else ["#", "["]
        i, production, path = begin, True, None
        while self.words[i:i + len(pfx)] == pfx:
            first = i + len(pfx)
            end = self.close[first - 1]
            if self.words[first:first + 2] == ["cfg", "("]:
                production = production and True in self.cfg_values(first + 2, end - 1)
            if self.words[first:end] == ["path", "=", "literal"]:
                literal = self.tokens[first + 2]
                spelling = self.source[literal.start:literal.end]
                if spelling.startswith("r"):
                    quote = spelling.index('"')
                    path = spelling[quote + 1:-quote]
                else:
                    path = json.loads(spelling)
            i = end + 1
        return i, production, path

    def visibility(self, i):
        if self.word(i) == "pub":
            return self.close.get(i + 1, i) + 1
        return i

    def modules(self, begin, end):
        """Direct module declarations, including test modules for the inventory."""
        i, production, _ = self.attrs(begin, inner=True)
        while i < end:
            next_i, builds, path = self.attrs(i)
            j = self.visibility(next_i)
            if self.word(j) == "mod" and self.word(j + 2) in (";", "{"):
                yield self.words[j + 1].removeprefix("r#"), j + 2, production and builds, path
                i = self.close.get(j + 2, j + 2) + 1
            else:
                i = self.close.get(next_i, next_i) + 1

    def skip_item(self, i, end):
        """Skip an attributed item, statement or match arm that can't build."""
        start = self.visibility(i)
        word = self.word(start)
        until_semicolon = word in ("use", "let", "static", "type") or (
            word == "const" and self.word(start + 1) not in ("fn", "unsafe", "{")
        )
        declaration = word in (
            "async", "const", "enum", "extern", "fn", "impl", "mod", "struct", "trait", "union",
            "unsafe",
        )
        while i < end:
            word = self.words[i]
            if word in (";", "}", ")", "]") or (
                word == "," and not (until_semicolon or declaration)
            ):
                return i + (word in (";", ","))
            if word == "{" and not until_semicolon:
                i = self.close[i] + 1
                if self.word(i) != "else":
                    return i
            else:
                i = self.close.get(i, i) + 1
        return i

    def references(self, begin, end):
        """Crate-root paths and the first segment of each grouped import."""
        i, production, _ = self.attrs(begin, inner=True)
        if not production:
            return
        while i < end:
            j, builds, _ = self.attrs(i)
            if j != i:
                i = j if builds else max(j + 1, self.skip_item(j, end))
                continue
            if self.words[i:i + 3] == ["crate", ":", ":"]:
                yield from self.import_roots(i + 3)
            if self.words[i] in PAIRS:
                close = self.close[i]
                yield from self.references(i + 1, close)
                i = close + 1
            else:
                i += 1

    def import_roots(self, i):
        if self.word(i) == "{":
            for start, _ in self.comma_items(i + 1, self.close[i]):
                yield from self.import_roots(start)
        elif self.word(i):
            yield self.word(i).removeprefix("r#"), self.site(i)


def test_file(path, source_root):
    if path.stem == "tests" or path.stem.endswith(("_test", "_tests")):
        return True
    path = path.resolve()
    return source_root in path.parents and "tests" in path.relative_to(source_root).parts


def module_body(parent, name, marker, declared_path, module_dir, attr_dir):
    if parent.words[marker] == "{":
        nested_dir = module_dir / name if declared_path is None else attr_dir / declared_path
        return parent, marker + 1, parent.close[marker], nested_dir, nested_dir
    if declared_path is not None:
        path = attr_dir / declared_path
        nested_dir = path.parent
    else:
        path = module_dir / f"{name}.rs"
        nested_dir = module_dir / name
        if not path.is_file():
            path = nested_dir / "mod.rs"
    if test_file(path, parent.source_root):
        return None
    if not path.is_file():
        raise ValueError(f"{parent.site(marker - 1)}: source not found for module {name}: {path}")
    source = Source(path, parent.source_root)
    return source, 0, len(source.words), nested_dir, path.parent


def module_references(body):
    if body is None:
        return
    source, begin, end, module_dir, attr_dir = body
    yield from source.references(begin, end)
    for name, marker, production, path in source.modules(begin, end):
        if production:
            yield from module_references(module_body(source, name, marker, path, module_dir, attr_dir))


def check(crate):
    manifest = crate / "layers.json"
    text = manifest.read_text(encoding="utf-8")
    layers = json.loads(text)
    areas = layers["modules"]
    source_root = (crate / "src").resolve()
    source = Source(source_root / "lib.rs", source_root)
    declarations = list(source.modules(0, len(source.words)))
    names = {name for name, _, _, _ in declarations}

    def line(offset):
        number = text.count("\n", 0, offset) + 1
        return f"{manifest}:{number}"

    def key_end(pattern):
        match = re.search(pattern, text)
        if match is None:
            raise ValueError(f"{manifest}: manifest keys must be written literally")
        return match.end()

    issues, open_links = [], {}
    open_start = key_end(r'"open"\s*:\s*\[')
    entries = re.compile(r'(?<!\\)"from"\s*:').finditer(text, open_start)
    for entry in layers["open"]:
        link = (entry["from"], entry["to"])
        match = next(entries, None)
        if match is None:
            raise ValueError(f"{manifest}: manifest keys must be written literally")
        site = line(match.start())
        if link in open_links or not entry["reason"].strip():
            issues.append(f"{site}: duplicate or unexplained open link: {' -> '.join(link)}")
        open_links[link] = site
    area_start = key_end(r'"modules"\s*:\s*\{')
    for name in sorted(areas.keys() - names):
        key = re.search(re.escape(json.dumps(name, ensure_ascii=False)) + r"\s*:", text[area_start:])
        site = line(area_start + key.start()) if key else manifest
        issues.append(f"{site}: area assigned to removed module {name}")
    for name, marker, _, _ in declarations:
        if name not in areas:
            issues.append(f"{source.site(marker - 1)}: module {name} has no area in {manifest}")
        elif areas[name] not in AREAS:
            issues.append(f"{manifest}: unknown area for {name}: {areas[name]}")
    if issues:
        return issues

    ranks = {module: AREAS.index(area) for module, area in areas.items()}
    found = set()
    for name, marker, production, path in declarations:
        if not production or areas[name] == "rest":
            continue
        body = module_body(source, name, marker, path, source.path.parent, source.path.parent)
        for target, site in module_references(body):
            if target not in ranks or ranks[name] >= ranks[target]:
                continue
            link = name, target
            if link not in open_links and link not in found:
                issues.append(f"{site}: upward link {name} -> {target} ({areas[name]} -> {areas[target]})")
            found.add(link)
    for link in sorted(open_links.keys() - found):
        issues.append(f"{open_links[link]}: stale upward link {' -> '.join(link)}; remove the entry")
    return issues


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--crate", type=Path, default=ROOT)
    args = parser.parse_args()
    try:
        issues = check(args.crate)
    except (OSError, ValueError, KeyError, TypeError) as error:
        issues = [str(error)]
    if issues:
        print("\n".join(issues), file=sys.stderr)
        return 1
    print("mc-module layers: module inventory and upward links match")
    return 0


if __name__ == "__main__":
    sys.exit(main())
