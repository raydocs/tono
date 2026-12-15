import importlib.util
import os
from pathlib import Path
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('rust_dev', Path(__file__).parents[1] / 'rust-dev.py')
dev = importlib.util.module_from_spec(spec)
spec.loader.exec_module(dev)


class RustDevTests(unittest.TestCase):
    def setUp(self):
        self.install = self.enterContext(patch.object(dev, 'install', return_value='/verified/sr'))
        self.run = self.enterContext(patch.object(dev.subprocess, 'call', return_value=17))
        self.enterContext(patch.dict(os.environ, {}, clear=True))
        self.enterContext(patch.object(dev.platform, 'system', return_value='Linux'))
        self.enterContext(patch.object(dev.platform, 'machine', return_value='x86_64'))
        self.enterContext(patch.object(dev.platform, 'libc_ver', return_value=('glibc', '2.39')))

    def test_native_core_reruns_tests_and_propagates_failure(self):
        with patch('sys.argv', ['rust-dev', 'test', 'tono-core']):
            self.assertEqual(dev.main(), 17)
        self.run.assert_called_once_with(
            ['rustup', 'run', '1.99.0', '/verified/sr', 'test', '--locked', '-p', 'tono-core',
             '--verify-reuse', '--no-capture'], cwd=dev.WINDOWS)

    def test_cargo_bypasses_install(self):
        with patch('sys.argv', ['rust-dev', 'build', 'tono-core', '--cargo']):
            dev.main()
        self.install.assert_not_called()
        self.run.assert_called_once_with(
            ['rustup', 'run', '1.99.0', 'cargo', 'build', '--locked', '-p', 'tono-core'], cwd=dev.WINDOWS)

    def test_explicit_target_stays_on_cargo(self):
        os.environ['CARGO_BUILD_TARGET'] = 'x86_64-pc-windows-msvc'
        with patch('sys.argv', ['rust-dev', 'build', 'tono-core']):
            dev.main()
        self.install.assert_not_called()
        self.assertEqual(self.run.call_args.args[0][3], 'cargo')
