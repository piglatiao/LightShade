"""Read-only Windows file integrity checks shared by release build tools."""
from __future__ import annotations

import os
from pathlib import Path


class LowIntegrityError(ValueError):
    """The file has a Low or Untrusted mandatory integrity label."""


def verify_file_integrity(path: Path) -> None:
    """Reject executable labels that lower a normal Windows launch below Explorer."""
    if os.name != 'nt':
        return
    import ctypes
    from ctypes import wintypes as W

    advapi = ctypes.WinDLL('advapi32', use_last_error=True)
    kernel = ctypes.WinDLL('kernel32', use_last_error=True)
    pointer = ctypes.c_void_p
    advapi.GetNamedSecurityInfoW.argtypes = [W.LPWSTR, ctypes.c_int, W.DWORD] + [ctypes.POINTER(pointer)] * 5
    advapi.GetNamedSecurityInfoW.restype = W.DWORD
    advapi.GetAce.argtypes = [pointer, W.DWORD, ctypes.POINTER(pointer)]
    advapi.GetAce.restype = W.BOOL
    advapi.GetSidSubAuthorityCount.argtypes = [pointer]
    advapi.GetSidSubAuthorityCount.restype = ctypes.POINTER(ctypes.c_ubyte)
    advapi.GetSidSubAuthority.argtypes = [pointer, W.DWORD]
    advapi.GetSidSubAuthority.restype = ctypes.POINTER(W.DWORD)
    kernel.LocalFree.argtypes = [pointer]
    kernel.LocalFree.restype = pointer
    sacl, descriptor = pointer(), pointer()
    # SE_FILE_OBJECT, LABEL_SECURITY_INFORMATION: query only; never change ACLs.
    error = advapi.GetNamedSecurityInfoW(str(path.resolve()), 1, 0x10, None, None, None, ctypes.byref(sacl), ctypes.byref(descriptor))
    if error:
        raise ctypes.WinError(error)
    try:
        if not sacl:
            return  # An unlabeled file does not lower a Medium caller.
        ace_count = ctypes.c_ushort.from_address(sacl.value + 4).value
        for index in range(ace_count):
            ace = pointer()
            if not advapi.GetAce(sacl, index, ctypes.byref(ace)):
                raise ctypes.WinError(ctypes.get_last_error())
            if ctypes.c_ubyte.from_address(ace.value).value != 0x11:
                continue  # SYSTEM_MANDATORY_LABEL_ACE_TYPE
            if ctypes.c_ubyte.from_address(ace.value + 1).value & 0x08:
                continue  # INHERIT_ONLY_ACE does not label this file.
            sid = ace.value + 8
            count = advapi.GetSidSubAuthorityCount(sid)[0]
            if count == 0:
                raise ValueError("Mandatory integrity label SID has no subauthorities.")
            level = advapi.GetSidSubAuthority(sid, count - 1)[0]
            if level < 0x2000:
                raise LowIntegrityError(
                    f"Executable has a Low/Untrusted integrity label (RID {level}); "
                    "Windows will lower its process and Explorer may reject its tray icon. "
                    "Build the output in a directory without an inherited Low label, "
                    "then move that verified file to its final location on the same volume."
                )
    finally:
        kernel.LocalFree(descriptor)
