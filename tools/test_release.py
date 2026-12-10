"""Headless release regression tests. Build once before running this module."""
import ctypes
from ctypes import wintypes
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
RELEASE = Path(os.environ.get('LIGHTSHADE_RELEASE', ROOT / 'LightShade.exe'))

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
            ('missing-dpi-theme', data.index(b'PerMonitorV2'), b'SystemAware '),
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

    def test_embedded_ui_manifest_is_accepted_without_starting_the_application(self):
        class ActivationContext(ctypes.Structure):
            _fields_ = [
                ('cbSize', wintypes.DWORD), ('dwFlags', wintypes.DWORD),
                ('lpSource', wintypes.LPCWSTR), ('wProcessorArchitecture', wintypes.WORD),
                ('wLangId', wintypes.WORD), ('lpAssemblyDirectory', wintypes.LPCWSTR),
                ('lpResourceName', ctypes.c_void_p), ('hModule', wintypes.HMODULE),
            ]
        kernel = ctypes.WinDLL('kernel32', use_last_error=True)
        kernel.CreateActCtxW.argtypes = [ctypes.POINTER(ActivationContext)]
        kernel.CreateActCtxW.restype = wintypes.HANDLE
        kernel.ReleaseActCtx.argtypes = [wintypes.HANDLE]
        kernel.ReleaseActCtx.restype = None
        context = ActivationContext(
            cbSize=ctypes.sizeof(ActivationContext), dwFlags=0x8,
            lpSource=str(RELEASE.resolve()), lpResourceName=1,
        )
        handle = kernel.CreateActCtxW(ctypes.byref(context))
        self.assertNotEqual(handle, ctypes.c_void_p(-1).value, ctypes.WinError(ctypes.get_last_error()))
        kernel.ReleaseActCtx(handle)

if __name__ == '__main__':
    unittest.main()
