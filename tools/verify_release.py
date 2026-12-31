"""Verify release integrity label, PE size, architecture, GUI subsystem, imports and resources without running it."""
from __future__ import annotations
import argparse
import struct
from pathlib import Path
from windows_integrity import verify_file_integrity
from embed_exe_icon import resource_location, verify_embedded_icon, verify_embedded_manifest

DEFAULT_MAX_SIZE = 1_000_000

# System DLLs used by this application; reject accidental compiler/external GUI runtimes.
SYSTEM_DLLS = {
    'advapi32.dll', 'bcrypt.dll', 'bcryptprimitives.dll', 'combase.dll', 'comctl32.dll', 'comdlg32.dll', 'dwmapi.dll',
    'gdi32.dll', 'kernel32.dll', 'kernelbase.dll', 'mf.dll', 'mfplat.dll',
    'mfreadwrite.dll', 'mfuuid.dll', 'msvcrt.dll', 'ntdll.dll', 'ole32.dll',
    'oleaut32.dll', 'propsys.dll', 'rpcrt4.dll', 'secur32.dll', 'shell32.dll',
    'shlwapi.dll', 'shcore.dll', 'ucrtbase.dll', 'user32.dll', 'userenv.dll',
    'uxtheme.dll', 'version.dll', 'windowscodecs.dll', 'winmm.dll', 'ws2_32.dll',
    'wtsapi32.dll',
}

def imports(data: bytes) -> list[str]:
    _, _, sections = resource_location(data)
    pe = struct.unpack_from('<I', data, 0x3c)[0]
    machine = struct.unpack_from('<H', data, pe + 4)[0]
    optional = pe + 24
    if machine != 0x8664 or struct.unpack_from('<H', data, optional)[0] != 0x20b:
        raise ValueError('Expected an x64 PE32+ executable.')
    if struct.unpack_from('<H', data, optional + 68)[0] != 2:
        raise ValueError('Expected the Windows GUI subsystem.')
    directories = optional + 112
    import_rva, import_size = struct.unpack_from('<II', data, directories + 8)
    delay_rva, delay_size = struct.unpack_from('<II', data, directories + 13 * 8)
    if delay_rva or delay_size:
        raise ValueError('Unexpected delay-loaded DLLs; audit them before release.')

    def offset(rva: int, length: int) -> int:
        for section in sections:
            delta = rva - section.virtual_address
            if 0 <= delta and delta + length <= section.raw_size:
                file_offset = section.raw_offset + delta
                if file_offset + length <= len(data):
                    return file_offset
        raise ValueError('Import data does not map to executable file contents.')

    names = []
    for relative in range(0, import_size, 20):
        descriptor = struct.unpack_from('<IIIII', data, offset(import_rva + relative, 20))
        if descriptor == (0, 0, 0, 0, 0):
            return sorted(set(names))
        name_rva = descriptor[3]
        chars = bytearray()
        for index in range(260):
            byte = data[offset(name_rva + index, 1)]
            if byte == 0:
                break
            chars.append(byte)
        else:
            raise ValueError('Unterminated DLL import name.')
        names.append(chars.decode('ascii').lower())
    raise ValueError('Missing import descriptor terminator.')

def verify(path: Path, icon: Path, max_size: int = DEFAULT_MAX_SIZE) -> list[str]:
    if max_size <= 0:
        raise ValueError("Maximum release size must be a positive byte count.")
    verify_file_integrity(path)
    data = path.read_bytes()
    if len(data) > max_size:
        raise ValueError(f"Release size {len(data)} bytes exceeds the maximum {max_size} bytes.")
    verify_embedded_icon(data, icon)
    verify_embedded_manifest(data)
    names = imports(data)
    if not names:
        raise ValueError('No DLL imports found.')
    external = [name for name in names if name not in SYSTEM_DLLS and not name.startswith(('api-ms-win-', 'ext-ms-win-'))]
    if external:
        raise ValueError('Non-system DLL dependency: ' + ', '.join(external))
    return names

def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('executable', type=Path)
    parser.add_argument('--icon', type=Path, default=Path('assets/lightshade.ico'))
    parser.add_argument(
        '--max-size', type=int, default=DEFAULT_MAX_SIZE, metavar='BYTES',
        help=f'maximum final executable size in bytes (default: {DEFAULT_MAX_SIZE})',
    )
    args = parser.parse_args()
    if args.max_size <= 0:
        parser.error('--max-size must be a positive byte count')
    names = verify(args.executable, args.icon, args.max_size)
    print(f'Verified standalone x64 GUI release: {args.executable} ({args.executable.stat().st_size} bytes)')
    print('Windows DLL imports: ' + ', '.join(names))

if __name__ == '__main__':
    main()
