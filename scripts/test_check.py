"""Exercise the real Cargo graph and an isolated git history."""

import json
import subprocess
import tempfile
import unittest
from contextlib import chdir
from pathlib import Path

import check


class Selection(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.metadata = json.loads(
            subprocess.check_output(
                ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
            )
        )
        cls.packages = {p["name"]: p for p in cls.metadata["packages"]}

    def quick(self, path):
        commands = list(check.checks("quick", self.metadata, {path}))
        return [arg for command in commands for arg in command]

    def test_shared_crates_reach_indirect_consumers(self):
        for owner in ["muz-types", "muz-rt", "muz-proto"]:
            with self.subTest(owner=owner):
                selected = check.affected(self.packages, {f"crates/{owner}/src/lib.rs"})
                self.assertTrue({owner, "muz-cli", "muzdesk"} <= selected)
        for path in ["Cargo.toml", "Cargo.lock", ".cargo/config.toml", "crates/gone/src/lib.rs"]:
            self.assertEqual(check.affected(self.packages, {path}), set(self.packages))
        self.assertIn("muz-cli", self.quick("crates/muz-score/Cargo.toml"))

    def test_each_non_rust_input_alone(self):
        inputs = {
            "std/mix.mz": ["muz-score", "X_cli_std_embedded", "X_cli_examples", "fmt"],
            "packs/piano.mz": ["muz-score", "X_cli_std_embedded", "X_cli_examples", "fmt"],
            "examples/polyrhythm_etude/bass.mz": ["X_cli_examples", "fmt"],
            "examples/centrifuge_band.mz": ["muzdesk", "X_cli_examples"],
            "docs/language-reference.md": ["X_cli_docs_blocks", "X_cli_docs"],
            "README.md": ["X_cli_docs_blocks"],
            "skills/mz-ab/SKILL.md": ["X_cli_docs_blocks"],
            "scripts/mz_vocal_worker.py": ["muz-plugins", "scripts/test_mz_vocal_worker.py"],
            "scripts/check.sh": ["scripts/test_check.py"],
        }
        for path, expected in inputs.items():
            with self.subTest(path=path):
                args = self.quick(path)
                self.assertLessEqual(set(expected), set(args))
                if path.startswith(("examples/", "packs/", "std/")):
                    self.assertIn("mz", args)
        self.assertNotIn("muz-kernels", self.quick("docs/README.md"))

    def test_suite_boundaries(self):
        fast = self.quick("crates/muz-types/src/lib.rs")
        self.assertIn("X_cli_examples", fast)
        self.assertIn("X_cli_acoustic_", fast)
        slow = list(check.checks("acoustic", self.metadata, set()))
        self.assertEqual(len(slow), 1)
        for crate, targets in check.ACOUSTIC.items():
            for target in targets:
                self.assertIn(target, slow[0])
                self.assertNotIn("--skip", slow[0])
                if target != "X_cli_examples":
                    self.assertNotIn(target, fast)
                edited = self.quick(f"crates/{crate}/tests/{target}.rs")
                self.assertIn(target, edited)
                if target == "X_cli_examples":
                    self.assertNotIn("--skip", edited)
        release = list(check.checks("release", self.metadata, set()))
        self.assertIn(["cargo", "test", "--locked", "--workspace", "--no-fail-fast"], release)
        self.assertTrue(any("--no-default-features" in cmd and "X_cli_build" in cmd for cmd in release))
        self.assertTrue(any("build" in cmd and "--all-targets" in cmd for cmd in release))
        self.assertTrue(any("mz" in cmd and "--check" in cmd for cmd in release))

    def test_local_main_and_worktree_changes(self):
        with tempfile.TemporaryDirectory() as tmp, chdir(tmp):
            git = check.git
            git("init", "-q", "-b", "main")
            git("config", "user.name", "Fixture")
            git("config", "user.email", "fixture@example.invalid")
            git("config", "commit.gpgSign", "false")
            git("config", "core.hooksPath", "/dev/null")
            Path("keep").touch()
            git("add", "keep")
            git("commit", "-qm", "base")
            _, empty = check.comparison_base(None)
            self.assertEqual(check.changed_paths(empty), {"keep"})
            git("update-ref", "refs/remotes/origin/main", "HEAD")
            for path in ["old file", "second"]:
                Path(path).touch()
                git("add", path)
                git("commit", "-qm", "local")
            label, base = check.comparison_base(None)
            self.assertEqual(label, "origin/main")
            self.assertEqual(check.changed_paths(base), {"old file", "second"})
            git("mv", "old file", "renamed")
            Path("keep").write_text("updated")
            Path("new\nfile").touch()
            self.assertEqual(check.changed_paths(base), {"keep", "second", "renamed", "new\nfile"})
            git("update-ref", "refs/remotes/origin/main", "HEAD")
            self.assertEqual(check.comparison_base(None)[1], git("rev-parse", "HEAD^").strip())
            self.assertEqual(check.comparison_base("HEAD~2")[1], base)
            self.assertIn("old file", check.changed_paths(git("rev-parse", "HEAD").strip()))


if __name__ == "__main__":
    unittest.main()
