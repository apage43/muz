#!/usr/bin/env python3
"""Headless gate regressions. No repository hooks or user settings are changed."""

import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest

import check
import measure

update = runpy.run_path(str(check.ROOT / 'tools/install-hooks.py'))['update']


class Selection(unittest.TestCase):
    def test_changed_inputs_include_both_sides_and_index_only_changes(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            env = check.environment(root)
            def git(*args):
                return subprocess.check_output(['git', *args], cwd=root, env=env).strip().decode()
            git('init', '-q', '-b', 'main')
            git('config', 'core.hooksPath', '/dev/null')
            git('config', 'user.name', 'Fixture')
            git('config', 'user.email', 'fixture@example.invalid')
            for path in ['old', 'index', 'local']:
                (root / path).write_text('first')
            git('add', 'old', 'index', 'local')
            git('commit', '-qm', 'base')
            base = git('rev-parse', 'HEAD')
            git('switch', '-qc', 'feature')
            git('mv', 'old', 'moved')
            git('commit', '-qm', 'rename')
            (root / 'index').write_text('staged')
            git('add', 'index')
            (root / 'index').write_text('first')
            (root / 'local').write_text('unstaged')
            (root / 'untracked\nfile').touch()
            self.assertEqual(check.comparison_base(None, root), base)
            self.assertEqual(check.changed_paths(base, root), {'old', 'moved', 'index', 'local', 'untracked\nfile'})
            self.assertEqual(check.changed_paths(check.comparison_base('HEAD', root), root),
                             {'index', 'local', 'untracked\nfile'})
            with self.assertRaises(ValueError):
                check.comparison_base('nonexistent-ref', root)

    def test_library_reaches_indirect_consumers_not_unrelated_packages(self):
        graph = {'book': set(), 'score': {'book'}, 'session': {'score'}, 'bmz': {'session'},
                 'desk': {'session'}, 'other': set()}
        consumers = {'book', 'score', 'session', 'bmz', 'desk'}
        for path in ('std/module.mz', 'packs/new.mz', 'pkg/book/reader.blood'):
            self.assertEqual(check.affected(graph, [path]), consumers)
        self.assertEqual(check.affected(graph, ['pkg/removed/package.blood']), set(graph))
        self.assertEqual(check.affected(graph, ['workspace.blood']), set(graph))
        self.assertEqual(check.affected(graph, ['pkg/desk/view.blood']), {'desk'})

    def test_repository_dependency_closure_includes_offline_and_live_outputs(self):
        owners = check.affected(check.dependencies(), ['pkg/voices/string.blood'])
        self.assertTrue({'sound', 'session', 'bmz', 'desk', 'clap', 'measure'} <= owners)
        self.assertNotIn('syntax', owners)

    def test_migration_only_checks_preservation(self):
        plan = list(check.quick({'session'}, ['pkg/session/migrate_inventory.blood']))
        self.assertIn(['python3', 'tools/check-migration.py', 'build/bmz'], plan)
        self.assertIn('headless', plan[0])


class Hooks(unittest.TestCase):
    def test_never_overwrite_or_remove_foreign_edited_or_symlink_hooks(self):
        with tempfile.TemporaryDirectory() as scratch:
            folder = Path(scratch)
            hook = folder / 'pre-push'
            update(folder, False)
            self.assertTrue(os.access(hook, os.X_OK))
            body = hook.read_bytes()
            update(folder, False)
            update(folder, True)
            self.assertFalse(hook.exists())
            for foreign in (b'other hook', body + b'echo custom\n'):
                hook.write_bytes(foreign)
                for remove in (True, False):
                    with self.assertRaises(ValueError):
                        update(folder, remove)
                    self.assertEqual(hook.read_bytes(), foreign)
            hook.unlink()
            target = folder / 'target'
            target.write_bytes(body)
            hook.symlink_to(target)
            for remove in (True, False):
                with self.assertRaises(ValueError):
                    update(folder, remove)
                self.assertTrue(hook.is_symlink())
                self.assertEqual(target.read_bytes(), body)


class Measurement(unittest.TestCase):
    def test_nearest_rank_and_deterministic_samples(self):
        rows = [{'max_ns': n, 'frames': 256, 'telemetry': [0.1]} for n in (5, 2, 4, 1, 3)]
        data = measure.summary(rows)
        self.assertEqual(data['max_ns'], {'runs': [5, 2, 4, 1, 3], 'p50': 3, 'p95': 5})
        rows[-1]['telemetry'] = [0.2]
        with self.assertRaisesRegex(ValueError, 'telemetry'):
            measure.summary(rows)
        rows[-1]['telemetry'] = [0.1]
        rows[-1]['frames'] -= 1
        with self.assertRaisesRegex(ValueError, 'frames'):
            measure.summary(rows)

    def test_review_is_not_a_hardware_pass_or_cross_machine_comparison(self):
        def report(p95, frames, cores=4):
            return {'machine': {'cores': cores}, 'protocol': 'sample', 'measurements': {
                '8.live': {'p99_ns': {'p50': 3, 'p95': p95}, 'frames': frames}}}
        before = report(5, 256)
        self.assertEqual(measure.compare(before, report(9, 256)), [])
        findings = measure.compare(before, report(10, 257))
        self.assertTrue(any('p99_ns' in f for f in findings))
        self.assertTrue(any('frames' in f for f in findings))
        with self.assertRaisesRegex(ValueError, 'Incompatible'):
            measure.compare(before, report(4, 256, 2))
        with self.assertRaisesRegex(ValueError, 'Missing baseline'):
            measure.compare({**before, 'measurements': {}}, before)


if __name__ == '__main__':
    unittest.main()
