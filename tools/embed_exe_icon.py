"""Embed the LightShade icon and Windows UI manifest in a linked PE executable."""

from __future__ import annotations

import argparse
import os
import struct
import tempfile
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from pathlib import Path

from windows_integrity import LowIntegrityError, verify_file_integrity

MANIFEST = Path(__file__).resolve().parent.parent / "assets/lightshade.manifest"

@dataclass
class Directory:
    children: list[tuple[int, Directory | bytes]] = field(default_factory=list)


@dataclass
class Section:
    name: bytes
    virtual_size: int
    virtual_address: int
    raw_size: int
    raw_offset: int


def align(value: int, boundary: int) -> int:
    return (value + boundary - 1) & ~(boundary - 1)


def read_icon_file(path: Path) -> tuple[list[bytes], bytes]:
    data = path.read_bytes()
    if len(data) < 6:
        raise ValueError(f"Invalid icon file: {path}")
    reserved, kind, count = struct.unpack_from("<HHH", data)
    if reserved != 0 or kind != 1 or count == 0:
        raise ValueError(f"Invalid icon file header: {path}")

    entries = []
    images = []
    for index in range(count):
        start = 6 + index * 16
        if start + 16 > len(data):
            raise ValueError("Icon file directory is truncated.")
        entry = data[start : start + 16]
        size, offset = struct.unpack_from("<II", entry, 8)
        image = data[offset : offset + size]
        if size == 0 or len(image) != size:
            raise ValueError("Icon file image data is truncated.")
        entries.append((entry, image))
        images.append(image)

    group = bytearray(struct.pack("<HHH", 0, 1, count))
    for index, (entry, image) in enumerate(entries, start=1):
        # GRPICONDIRENTRY is the ICO directory entry with a resource ID appended.
        group.extend(entry[:12])
        group.extend(struct.pack("<H", index))
    return images, bytes(group)


def make_resource_section(images: list[bytes], group: bytes, image_base_rva: int, manifest: bytes) -> bytes:
    root = Directory()
    image_type = Directory()
    group_type = Directory()
    root.children.extend(((3, image_type), (14, group_type)))

    for resource_id, image in enumerate(images, start=1):
        image_name = Directory()
        image_name.children.append((0x0409, image))
        image_type.children.append((resource_id, image_name))

    group_name = Directory()
    group_name.children.append((0x0409, group))
    group_type.children.append((1, group_name))

    manifest_language = Directory(children=[(0x0409, manifest)])
    manifest_type = Directory(children=[(1, manifest_language)])
    root.children.append((24, manifest_type))

    directories = [root]
    index = 0
    while index < len(directories):
        for _, child in directories[index].children:
            if isinstance(child, Directory):
                directories.append(child)
        index += 1

    blobs = []
    for directory in directories:
        for _, child in directory.children:
            if isinstance(child, bytes):
                blobs.append(child)

    directory_offsets = {}
    position = 0
    for directory in directories:
        directory_offsets[id(directory)] = position
        position += 16 + 8 * len(directory.children)

    data_entry_offsets = {}
    for blob in blobs:
        data_entry_offsets[id(blob)] = position
        position += 16

    position = align(position, 4)
    blob_offsets = {}
    for blob in blobs:
        blob_offsets[id(blob)] = position
        position += len(blob)

    section = bytearray(position)
    for directory in directories:
        directory_offset = directory_offsets[id(directory)]
        entries = directory.children
        named_count = 0
        id_count = len(entries) - named_count
        struct.pack_into("<IIHHHH", section, directory_offset, 0, 0, 0, 0, named_count, id_count)
        for index, (resource_id, child) in enumerate(entries):
            child_offset = (
                directory_offsets[id(child)] | 0x80000000
                if isinstance(child, Directory)
                else data_entry_offsets[id(child)]
            )
            struct.pack_into("<II", section, directory_offset + 16 + index * 8, resource_id, child_offset)

    for blob in blobs:
        struct.pack_into(
            "<IIII",
            section,
            data_entry_offsets[id(blob)],
            image_base_rva + blob_offsets[id(blob)],
            len(blob),
            0,
            0,
        )
        start = blob_offsets[id(blob)]
        section[start : start + len(blob)] = blob

    return bytes(section)


def resource_location(executable: bytes) -> tuple[int, int, list[Section]]:
    if len(executable) < 0x40 or executable[:2] != b"MZ":
        raise ValueError("Input file is not a Windows executable.")

    pe_offset = struct.unpack_from("<I", executable, 0x3C)[0]
    if pe_offset + 24 > len(executable) or executable[pe_offset : pe_offset + 4] != b"PE\0\0":
        raise ValueError("Input file has an invalid PE header.")

    file_header = pe_offset + 4
    section_count = struct.unpack_from("<H", executable, file_header + 2)[0]
    optional_size = struct.unpack_from("<H", executable, file_header + 16)[0]
    optional = file_header + 20
    if optional + optional_size > len(executable):
        raise ValueError("PE optional header is truncated.")
    magic = struct.unpack_from("<H", executable, optional)[0]
    if magic == 0x20B:
        directories_offset = 112
    elif magic == 0x10B:
        directories_offset = 96
    else:
        raise ValueError("Unsupported PE optional header format.")
    if optional_size < directories_offset + 24:
        raise ValueError("PE optional header does not contain a resource directory entry.")

    section_table = optional + optional_size
    if section_table + section_count * 40 > len(executable):
        raise ValueError("PE section table is truncated.")

    sections = []
    for index in range(section_count):
        offset = section_table + index * 40
        name = executable[offset : offset + 8].rstrip(b"\0")
        virtual_size, virtual_address, raw_size, raw_offset = struct.unpack_from("<IIII", executable, offset + 8)
        sections.append(Section(name, virtual_size, virtual_address, raw_size, raw_offset))

    resource_rva, resource_size = struct.unpack_from(
        "<II", executable, optional + directories_offset + 16
    )
    if not resource_rva or not resource_size:
        raise ValueError("The executable has no Windows resource directory.")
    return resource_rva, resource_size, sections


def verify_embedded_icon(executable: bytes, icon_path: Path) -> None:
    expected_images, expected_group = read_icon_file(icon_path)
    resource_rva, resource_size, sections = resource_location(executable)
    resource_section = next(
        (section for section in sections if section.virtual_address <= resource_rva < section.virtual_address + max(section.virtual_size, section.raw_size)),
        None,
    )
    if resource_section is None or resource_rva + resource_size > resource_section.virtual_address + max(
        resource_section.virtual_size, resource_section.raw_size
    ):
        raise ValueError("PE resource directory does not map to a valid section.")

    section_delta = resource_section.raw_offset - resource_section.virtual_address

    def resource_offset(rva: int, size: int) -> int:
        offset = rva + section_delta
        if rva < resource_rva or rva + size > resource_rva + resource_size:
            raise ValueError("Icon resource data is outside the resource directory.")
        if offset < 0 or offset + size > len(executable):
            raise ValueError("Icon resource data is outside the executable.")
        return offset

    def directory_entries(offset: int) -> list[tuple[int, int]]:
        if offset < 0 or offset + 16 > len(executable):
            raise ValueError("PE resource directory entry is truncated.")
        named_count, id_count = struct.unpack_from("<HH", executable, offset + 12)
        count = named_count + id_count
        entries_offset = offset + 16
        if entries_offset + count * 8 > len(executable):
            raise ValueError("PE resource directory entries are truncated.")
        return list(struct.iter_unpack("<II", executable[entries_offset : entries_offset + count * 8]))

    root = resource_offset(resource_rva, 16)
    type_entries = directory_entries(root)
    icon_types = [offset for resource_type, offset in type_entries if resource_type == 3]
    group_types = [offset for resource_type, offset in type_entries if resource_type == 14]
    if len(icon_types) != 1 or len(group_types) != 1:
        raise ValueError("PE resource directory does not contain both ICON and GROUP_ICON types.")

    def child_directory(encoded_offset: int) -> int:
        if encoded_offset & 0x80000000 == 0:
            raise ValueError("Malformed PE icon resource directory.")
        return resource_offset(resource_rva + (encoded_offset & 0x7FFFFFFF), 16)

    icon_names = directory_entries(child_directory(icon_types[0]))
    if len(icon_names) != len(expected_images):
        raise ValueError(f"Expected {len(expected_images)} embedded icon sizes; found {len(icon_names)}.")

    embedded_images: dict[int, bytes] = {}
    for resource_id, encoded_language in icon_names:
        language_directory = directory_entries(child_directory(encoded_language))
        if len(language_directory) != 1 or language_directory[0][0] != 1033:
            raise ValueError("Embedded icon image has an invalid language resource directory.")
        data_entry = resource_offset(
            resource_rva + (language_directory[0][1] & 0x7FFFFFFF), 16
        )
        image_rva, image_size, _, _ = struct.unpack_from("<IIII", executable, data_entry)
        image_offset = resource_offset(image_rva, image_size)
        embedded_images[resource_id] = executable[image_offset : image_offset + image_size]

    group_names = directory_entries(child_directory(group_types[0]))
    if len(group_names) != 1:
        raise ValueError("PE resource directory should contain exactly one LightShade group icon.")
    group_language = directory_entries(child_directory(group_names[0][1]))
    if len(group_language) != 1 or group_language[0][0] != 1033:
        raise ValueError("LightShade group icon has an invalid language resource directory.")
    group_entry = resource_offset(resource_rva + (group_language[0][1] & 0x7FFFFFFF), 16)
    group_rva, group_size, _, _ = struct.unpack_from("<IIII", executable, group_entry)
    group_data = resource_offset(group_rva, group_size)
    if executable[group_data : group_data + group_size] != expected_group:
        raise ValueError("Embedded LightShade group icon does not match the ICO source file.")

    for resource_id, expected_image in enumerate(expected_images, start=1):
        actual = embedded_images.get(resource_id)
        if actual != expected_image:
            raise ValueError(f"Embedded LightShade icon image {resource_id} does not match the ICO source file.")


def read_resource(executable: bytes, resource_type: int, resource_id: int) -> bytes:
    resource_rva, resource_size, sections = resource_location(executable)

    def offset(relative: int, size: int) -> int:
        if relative < 0 or relative + size > resource_size:
            raise ValueError("Resource data is outside its directory.")
        rva = resource_rva + relative
        for section in sections:
            delta = rva - section.virtual_address
            if 0 <= delta and delta + size <= section.raw_size:
                start = section.raw_offset + delta
                if start + size <= len(executable):
                    return start
        raise ValueError("Resource does not map to executable data.")

    relative = 0
    for resource_key in (resource_type, resource_id, 0x0409):
        start = offset(relative, 16)
        named, ids = struct.unpack_from("<HH", executable, start + 12)
        start = offset(relative + 16, (named + ids) * 8)
        entries = struct.iter_unpack("<II", executable[start:start + (named + ids) * 8])
        entry = next((value for key, value in entries if key == resource_key), None)
        if entry is None:
            raise ValueError(f"Missing resource {resource_type}/{resource_id}.")
        if resource_key != 0x0409 and entry & 0x80000000 == 0:
            raise ValueError("Expected a resource directory.")
        if resource_key == 0x0409 and entry & 0x80000000:
            raise ValueError("Expected resource data.")
        relative = entry & 0x7fffffff
    start = offset(relative, 16)
    rva, size = struct.unpack_from("<II", executable, start)
    start = offset(rva - resource_rva, size)
    return executable[start:start + size]


def verify_embedded_manifest(executable: bytes) -> None:
    manifest = read_resource(executable, 24, 1)
    if manifest != MANIFEST.read_bytes():
        raise ValueError("Embedded Windows UI/DPI manifest does not match the source.")
    root = ET.fromstring(manifest)
    long_path = root.find(
        "{urn:schemas-microsoft-com:asm.v3}application/"
        "{urn:schemas-microsoft-com:asm.v3}windowsSettings/"
        "{http://schemas.microsoft.com/SMI/2016/WindowsSettings}longPathAware"
    )
    if long_path is None or (long_path.text or "").strip().lower() != "true":
        raise ValueError("Windows manifest must enable longPathAware.")


def write_verified_executable(data: bytes, destination: Path) -> None:
    """Publish from a verified same-volume file without changing any directory ACL."""
    destination = destination.absolute()
    destination.parent.mkdir(parents=True, exist_ok=True)
    candidates = [destination.parent]
    if os.name == "nt":
        candidates.extend(destination.parent.parents)
    device = destination.parent.stat().st_dev
    for directory in candidates:
        if directory.stat().st_dev != device:
            continue
        temporary = None
        try:
            try:
                output = tempfile.NamedTemporaryFile(
                    prefix=destination.name + ".", suffix=".tmp", dir=directory, delete=False
                )
            except PermissionError:
                if directory == destination.parent:
                    raise
                continue
            with output:
                temporary = Path(output.name)
                output.write(data)
                output.flush()
                os.fsync(output.fileno())
            try:
                verify_file_integrity(temporary)
            except LowIntegrityError:
                continue
            # A same-volume rename retains this file's verified label, unlike
            # recreating a file in a destination that inherits a Low label.
            os.replace(temporary, destination)
            temporary = None
            verify_file_integrity(destination)
            if directory != destination.parent:
                print(f"Published from a normal-integrity temporary file in {directory}")
            return
        finally:
            if temporary is not None:
                temporary.unlink(missing_ok=True)
    raise LowIntegrityError(
        "No writable same-volume directory produced a normal-integrity file; "
        "the existing release was kept. Choose an output on a normal-integrity volume."
    )


def embed_icon(source: Path, destination: Path, icon_path: Path) -> None:
    pe = bytearray(source.read_bytes())
    if len(pe) < 0x40 or pe[:2] != b"MZ":
        raise ValueError("Input file is not a Windows executable.")

    pe_offset = struct.unpack_from("<I", pe, 0x3C)[0]
    file_header = pe_offset + 4
    if pe[pe_offset : pe_offset + 4] != b"PE\0\0":
        raise ValueError("Input file has an invalid PE header.")
    section_count = struct.unpack_from("<H", pe, file_header + 2)[0]
    optional_size = struct.unpack_from("<H", pe, file_header + 16)[0]
    optional = file_header + 20
    magic = struct.unpack_from("<H", pe, optional)[0]
    if magic == 0x20B:
        directories_offset = 112
        directory_count_offset = 108
    elif magic == 0x10B:
        directories_offset = 96
        directory_count_offset = 92
    else:
        raise ValueError("Unsupported PE optional header format.")
    if optional_size < directories_offset + 24:
        raise ValueError("PE optional header does not contain a resource directory entry.")

    section_table = optional + optional_size
    if section_table + section_count * 40 > len(pe):
        raise ValueError("PE section table is truncated.")

    sections = []
    for index in range(section_count):
        offset = section_table + index * 40
        name = pe[offset : offset + 8].rstrip(b"\0")
        virtual_size, virtual_address, raw_size, raw_offset = struct.unpack_from("<IIII", pe, offset + 8)
        sections.append((offset, name, virtual_size, virtual_address, raw_size, raw_offset))
    if any(name == b".rsrc" for _, name, *_ in sections):
        raise ValueError("Input executable already has a .rsrc section; use the original, unmodified build.")

    security_offset = directories_offset + 8 * 4
    if optional_size >= security_offset + 8:
        certificate_offset, certificate_size = struct.unpack_from("<II", pe, optional + security_offset)
        if certificate_offset and certificate_size:
            raise ValueError("Cannot add icon resources to a signed executable without invalidating its signature.")

    size_headers = struct.unpack_from("<I", pe, optional + 60)[0]
    section_header = section_table + section_count * 40
    if section_header + 40 > size_headers:
        raise ValueError("PE headers have no free section-table slot for the icon resource.")

    file_alignment = struct.unpack_from("<I", pe, optional + 36)[0]
    section_alignment = struct.unpack_from("<I", pe, optional + 32)[0]
    if not file_alignment or not section_alignment:
        raise ValueError("PE header has invalid alignment values.")

    images, group = read_icon_file(icon_path)
    resource_rva = align(
        max(virtual_address + max(virtual_size, raw_size) for _, _, virtual_size, virtual_address, raw_size, _ in sections),
        section_alignment,
    )
    resource_data = make_resource_section(images, group, resource_rva, MANIFEST.read_bytes())
    raw_offset = align(len(pe), file_alignment)
    raw_size = align(len(resource_data), file_alignment)

    if len(pe) < raw_offset:
        pe.extend(bytes(raw_offset - len(pe)))
    pe.extend(resource_data)
    pe.extend(bytes(raw_size - len(resource_data)))

    # Append an IMAGE_SECTION_HEADER for the read-only icon resource directory.
    pe[section_header : section_header + 40] = bytes(40)
    pe[section_header : section_header + 8] = b".rsrc\0\0\0"
    struct.pack_into("<IIIIIIHHI", pe, section_header + 8, len(resource_data), resource_rva, raw_size, raw_offset, 0, 0, 0, 0, 0x40000040)

    struct.pack_into("<H", pe, file_header + 2, section_count + 1)
    struct.pack_into("<I", pe, optional + 8, struct.unpack_from("<I", pe, optional + 8)[0] + raw_size)
    size_of_image = align(resource_rva + len(resource_data), section_alignment)
    struct.pack_into("<I", pe, optional + 56, size_of_image)
    struct.pack_into("<II", pe, optional + directories_offset + 16, resource_rva, len(resource_data))
    number_of_directories = struct.unpack_from("<I", pe, optional + directory_count_offset)[0]
    if number_of_directories < 3:
        struct.pack_into("<I", pe, optional + directory_count_offset, 3)

    destination.parent.mkdir(parents=True, exist_ok=True)
    verify_embedded_icon(bytes(pe), icon_path)
    verify_embedded_manifest(bytes(pe))
    write_verified_executable(bytes(pe), destination)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", type=Path, help="Unmodified Windows executable produced by cargo build")
    parser.add_argument("output", type=Path, help="Output executable path")
    parser.add_argument("--icon", type=Path, default=Path("assets/lightshade.ico"))
    parser.add_argument("--verify", action="store_true", help="Verify an executable with an embedded LightShade icon")
    args = parser.parse_args()
    if args.verify:
        verify_embedded_icon(args.input.read_bytes(), args.icon)
        verify_embedded_manifest(args.input.read_bytes())
    else:
        embed_icon(args.input, args.output, args.icon)
    print(f"Verified LightShade icon in {args.input if args.verify else args.output}")


if __name__ == "__main__":
    main()
