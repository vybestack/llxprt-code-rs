import unittest
from unittest.mock import patch

from ci_scope import classify, scope


class ScopeTests(unittest.TestCase):
    def test_chat_only(self):
        self.assertEqual(classify([b'llxprt-chat/Cargo.lock', b'llxprt-chat/tests/pty/mod.rs']), (True, False))

    def test_worker_only(self):
        self.assertEqual(classify([b'Cargo.toml', b'crates/worker/src/lib.rs', b'xtask/src/main.rs']), (False, True))

    def test_shared(self):
        for path in (b'.cargo/config.toml', b'registry-vendor/dep/lib.rs', b'.github/workflows/ci.yml'):
            self.assertEqual(classify([path]), (True, True))

    @patch('ci_scope.subprocess.run')
    def test_cross_component_move_and_deletion(self, run):
        run.return_value.returncode = 0
        run.return_value.stdout = b'llxprt-chat/old\nname\0src/new\0'
        self.assertEqual(scope('abc'), (True, True))
        self.assertIn('--no-renames', run.call_args.args[0])
        run.return_value.stdout = b'llxprt-chat/deleted\0'
        self.assertEqual(scope('abc'), (True, False))

    @patch('ci_scope.subprocess.run')
    def test_full_coverage_without_diff(self, run):
        for base in ('', '0' * 40):
            self.assertEqual(scope(base), (True, True))
        run.assert_not_called()
        run.return_value.returncode = 128
        self.assertEqual(scope('abc'), (True, True))


if __name__ == '__main__':
    unittest.main()
