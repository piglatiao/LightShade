"""Headless release regression tests. Build once before running this module."""
import os
import struct
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from embed_exe_icon import embed_icon
from verify_release import verify

ROOT = Path(__file__).resolve().parent.parent
ICON = ROOT / 'assets/lightshade.ico'
SOURCE = ROOT / 'target/release/lightshade.exe'
RELEASE = ROOT / 'LightShade.exe'

class ReleaseTests(unittest.TestCase):
    def setUp(self):
        root = ROOT / 'target/test-data'
        root.mkdir(parents=True, exist_ok=True)
        self.temp = tempfile.TemporaryDirectory(prefix='release-', dir=root)
        self.directory = Path(self.temp.name)
        self.addCleanup(self.temp.cleanup)

    def test_valid_release_and_corrupt_architecture_subsystem_external_runtime(self):
        data = RELEASE.read_bytes()
        self.assertIn('kernel32.dll', verify(RELEASE, ICON))
        pe = struct.unpack_from('<I', data, 0x3c)[0]
        for name, offset, replacement in [
            ('wrong-machine', pe + 4, struct.pack('<H', 0x14c)),
            ('console', pe + 24 + 68, struct.pack('<H', 3)),
            ('external-dll', data.lower().index(b'gdi32.dll'), b'other.dll'),
        ]:
            damaged = bytearray(data)
            damaged[offset:offset + len(replacement)] = replacement
            path = self.directory / (name + '.exe')
            path.write_bytes(damaged)
            with self.subTest(name=name), self.assertRaises(ValueError):
                verify(path, ICON)

    def test_busy_output_leaves_old_release_and_cleans_temporary_file(self):
        destination = self.directory / 'LightShade.exe'
        old = b'old artifact must survive'
        destination.write_bytes(old)
        with patch('embed_exe_icon.os.replace', side_effect=PermissionError('running executable')):
            with self.assertRaises(PermissionError):
                embed_icon(SOURCE, destination, ICON)
        self.assertEqual(destination.read_bytes(), old)
        self.assertEqual(list(self.directory.iterdir()), [destination])
        embed_icon(SOURCE, destination, ICON)
        verify(destination, ICON)
        self.assertEqual(list(self.directory.iterdir()), [destination])

if __name__ == '__main__':
    unittest.main()
