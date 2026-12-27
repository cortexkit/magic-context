#!/usr/bin/env python3
"""Exercise the module layer guard on small Rust source trees."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

GUARD = Path(__file__).with_name("check-module-layers.py")


class LayersTest(unittest.TestCase):
    def run_guard(self, files=None, modules=None):
        tree = {
            "lib.rs": "pub mod low;\nmod top;\n",
            "low.rs": "fn read() {}\n",
            "top.rs": "use crate::low;\n",
        }
        tree.update(files or {})
        if modules is None:
            modules = {"low": "ports", "top": "rest"}
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for name, source in tree.items():
                path = root / "src" / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(source, encoding="utf-8")
            (root / "layers.json").write_text(
                json.dumps({"modules": modules}, indent=2), encoding="utf-8"
            )
            return subprocess.run(
                [sys.executable, "-B", str(GUARD), "--crate", str(root)],
                capture_output=True, text=True, check=False,
            )

    def assert_rejects(self, result, *messages):
        self.assertEqual(result.returncode, 1, result.stderr)
        for message in messages:
            self.assertIn(message, result.stderr)

    def test_upward_link_names_the_source_and_line(self):
        self.assert_rejects(
            self.run_guard({"low.rs": "\nfn read() { crate::top::value(); }"}),
            "low.rs:2: upward link low -> top (ports -> rest)",
        )

    def test_grouped_and_nested_paths_cannot_hide_a_link(self):
        self.assert_rejects(self.run_guard({
            "low.rs": '#[path = r#"detail.rs"#] mod nested;',
            "detail.rs": "use crate::{self as root, low,\n {top::{Value, self}}};",
        }), "detail.rs:2: upward link low -> top")

    def test_moved_modules_are_re_exports_and_not_inventory_entries(self):
        result = self.run_guard({"lib.rs": "pub use mc_db::context_db;\npub mod low;\nmod top;"})
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_inventory_must_match_root_declarations(self):
        self.assert_rejects(self.run_guard(modules={"top": "rest", "old": "ports"}),
                            "lib.rs:1: module low has no area",
                            "layers.json:4: area assigned to removed module old")

    def test_comments_and_literals_do_not_count(self):
        result = self.run_guard({"low.rs": r'''
            // use crate::top;
            /* nested /* crate::top::X */ use crate::{top}; */
            const A: &str = "escaped \" quote crate::top";
            const B: &[u8] = br###"crate::top::{self}"###;
            const C: char = '{';
        '''})
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_test_only_code_does_not_count(self):
        result = self.run_guard({
            "lib.rs": "pub mod low; mod top; #[cfg(test)] mod root_tests;",
            "low.rs": '''
                #[cfg(test)] use crate::{top};
                #[cfg(all(feature = "extra", test))]
                #[allow(unused)]
                fn check() { crate::top::check(); }
                #[cfg(test)] const TYPES: Option<Result<(), crate::top::Error>> = None;
                #[cfg(test)] fn check_types<T, U: crate::top::Trait>() {}
                #[cfg(test)] mod tests { use crate::top; }
                #[path = "fixture_tests.rs"] mod fixture;
                mod inline { #![cfg(test)] use crate::top; }
                mod nested;
            ''',
            "low/nested.rs": "#![cfg(test)] use crate::top;",
            "fixture_tests.rs": "use crate::top;",
            "root_tests.rs": "use crate::top;",
        }, modules={"low": "ports", "top": "rest", "root_tests": "ports"})
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_feature_and_platform_code_still_counts(self):
        self.assert_rejects(self.run_guard({"low.rs": '''
            #[cfg(any(test, windows))] use crate::top;
        '''}), "low.rs:2: upward link low -> top")
        self.assert_rejects(self.run_guard({"low.rs": '''
            #[cfg(not(test))] use crate::top;
        '''}), "low.rs:2: upward link low -> top")


if __name__ == "__main__":
    unittest.main(verbosity=2)
