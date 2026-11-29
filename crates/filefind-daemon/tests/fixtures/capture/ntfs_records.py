"""
Read and write capture and fixture files, and parse the USN records inside their buffers.

`FSCTL_ENUM_USN_DATA` and `FSCTL_READ_USN_JOURNAL` both return an 8-byte header followed by packed `USN_RECORD_V2`
or `USN_RECORD_V3` records, each starting with its `u32` length.
A capture file stores every `DeviceIoControl` call as a frame:
the `u32` byte count it returned, the `i32` Win32 error code or zero, and the returned bytes.
A fixture file stores only the buffers, each as its `u32` byte length and the bytes,
which is the format `src/test_fixtures.rs` reads.
"""

from __future__ import annotations

import struct
from dataclasses import dataclass
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from collections.abc import Iterable, Iterator
    from pathlib import Path
    from typing import BinaryIO

# Masks the 16-bit sequence number out of a file reference, as the daemon does.
REFERENCE_MASK = 0x0000_FFFF_FFFF_FFFF
ROOT_REFERENCE = 5
# Metadata files below this reference are never indexed.
FIRST_USER_REFERENCE = 24
HEADER_SIZE = 8
FILE_ATTRIBUTE_DIRECTORY = 0x10

USN_REASON_DATA_OVERWRITE = 0x0000_0001
USN_REASON_FILE_CREATE = 0x0000_0100
USN_REASON_FILE_DELETE = 0x0000_0200
USN_REASON_RENAME_OLD_NAME = 0x0000_1000
USN_REASON_RENAME_NEW_NAME = 0x0000_2000
USN_REASON_CLOSE = 0x8000_0000

VERSION_2_MINIMUM_LENGTH = 60
VERSION_3_MINIMUM_LENGTH = 76

FRAME_HEADER = struct.Struct("<Ii")
LENGTH_PREFIX = struct.Struct("<I")
VERSION_2_FIELDS = struct.Struct("<QQqqIIIIHH")
VERSION_3_REFERENCES = struct.Struct("<QQQQ")
VERSION_3_FIELDS = struct.Struct("<qqIIIIHH")


@dataclass(frozen=True)
class Frame:
    """One recorded `DeviceIoControl` call of a capture file."""

    bytes_returned: int
    error: int
    data: bytes


@dataclass(frozen=True)
class UsnRecord:
    """One parsed `USN_RECORD_V2` or `USN_RECORD_V3` with its raw bytes."""

    raw: bytes
    major_version: int
    file_reference: int
    parent_reference: int
    usn: int
    timestamp: int
    reason: int
    attributes: int
    name_offset: int
    name_units: tuple[int, ...]

    @property
    def name(self) -> str:
        """The file name, with unpaired surrogates replaced like the daemon decodes them."""
        return units_to_text(self.name_units, errors="replace")

    @property
    def is_directory(self) -> bool:
        """Whether the record describes a directory."""
        return bool(self.attributes & FILE_ATTRIBUTE_DIRECTORY)

    @property
    def length(self) -> int:
        """The record length including its alignment padding."""
        return len(self.raw)

    def has_reason(self, flags: int) -> bool:
        """Return whether the record has any of the reason `flags`."""
        return bool(self.reason & flags)


def units_to_text(units: Iterable[int], *, errors: str = "surrogatepass") -> str:
    """Decode UTF-16 code units, keeping unpaired surrogates unless `errors` says otherwise."""
    unit_list = list(units)
    return struct.pack(f"<{len(unit_list)}H", *unit_list).decode("utf-16-le", errors=errors)


def read_frames(path: Path) -> Iterator[Frame]:
    """Yield every frame of a capture file."""
    data = path.read_bytes()
    offset = 0
    while offset + FRAME_HEADER.size <= len(data):
        bytes_returned, error = FRAME_HEADER.unpack_from(data, offset)
        offset += FRAME_HEADER.size
        yield Frame(bytes_returned, error, data[offset : offset + bytes_returned])
        offset += bytes_returned


def write_frame(handle: BinaryIO, data: bytes, bytes_returned: int, error: int) -> None:
    """Append one frame to an open binary capture file."""
    handle.write(FRAME_HEADER.pack(bytes_returned, error))
    handle.write(data[:bytes_returned])


def read_fixture(path: Path) -> list[bytes]:
    """Read the buffers of a fixture file."""
    data = path.read_bytes()
    buffers = []
    offset = 0
    while offset + LENGTH_PREFIX.size <= len(data):
        (length,) = LENGTH_PREFIX.unpack_from(data, offset)
        offset += LENGTH_PREFIX.size
        buffers.append(data[offset : offset + length])
        offset += length
    return buffers


def write_fixture(path: Path, buffers: Iterable[bytes]) -> None:
    """Write buffers as a fixture file."""
    with path.open("wb") as handle:
        for buffer in buffers:
            handle.write(LENGTH_PREFIX.pack(len(buffer)))
            handle.write(buffer)


def split_records(buffer: bytes) -> Iterator[bytes]:
    """Yield the raw records after the buffer header, stopping like `usn_buffer::records`."""
    offset = HEADER_SIZE
    while offset + LENGTH_PREFIX.size <= len(buffer):
        (length,) = LENGTH_PREFIX.unpack_from(buffer, offset)
        if length == 0 or offset + length > len(buffer):
            return
        yield buffer[offset : offset + length]
        offset += length


def parse_record(raw: bytes) -> UsnRecord | None:
    """Parse a version 2 or 3 record, or return None for other versions and short records."""
    if len(raw) < VERSION_2_MINIMUM_LENGTH:
        return None
    (major_version,) = struct.unpack_from("<H", raw, 4)
    if major_version == 2:  # noqa: PLR2004
        (
            file_reference,
            parent_reference,
            usn,
            timestamp,
            reason,
            _source_info,
            _security_id,
            attributes,
            name_length,
            name_offset,
        ) = VERSION_2_FIELDS.unpack_from(raw, 8)
    elif major_version == 3 and len(raw) >= VERSION_3_MINIMUM_LENGTH:  # noqa: PLR2004
        file_reference, _, parent_reference, _ = VERSION_3_REFERENCES.unpack_from(raw, 8)
        (
            usn,
            timestamp,
            reason,
            _source_info,
            _security_id,
            attributes,
            name_length,
            name_offset,
        ) = VERSION_3_FIELDS.unpack_from(raw, 40)
    else:
        return None
    name_bytes = raw[name_offset : name_offset + name_length]
    units = struct.unpack(f"<{len(name_bytes) // 2}H", name_bytes[: len(name_bytes) // 2 * 2])
    return UsnRecord(
        raw=raw,
        major_version=major_version,
        file_reference=file_reference & REFERENCE_MASK,
        parent_reference=parent_reference & REFERENCE_MASK,
        usn=usn,
        timestamp=timestamp,
        reason=reason,
        attributes=attributes,
        name_offset=name_offset,
        name_units=units,
    )


def buffer_records(buffer: bytes) -> list[UsnRecord]:
    """Parse every record of one buffer."""
    return [record for raw in split_records(buffer) if (record := parse_record(raw)) is not None]


def capture_buffers(path: Path) -> list[bytes]:
    """The buffers of the successful calls of a capture file, in call order."""
    return [frame.data for frame in read_frames(path) if frame.error == 0 and frame.bytes_returned >= HEADER_SIZE]


def capture_records(path: Path) -> list[UsnRecord]:
    """Every record of the successful calls of a capture file, in call order."""
    return [record for buffer in capture_buffers(path) for record in buffer_records(buffer)]


def enumerated_entries(path: Path) -> dict[int, UsnRecord]:
    """The MFT enumeration records of a capture file by masked file reference."""
    return {record.file_reference: record for record in capture_records(path)}


def resolve_path(entries: dict[int, UsnRecord], reference: int) -> str | None:
    """Return the path of `reference` below the root, joined with backslashes, or None if a parent is missing."""
    parts = []
    current = reference
    while current != ROOT_REFERENCE:
        entry = entries.get(current)
        if entry is None or len(parts) > len(entries):
            return None
        parts.append(entry.name)
        current = entry.parent_reference
    return "\\".join(reversed(parts))


def ancestors(entries: dict[int, UsnRecord], references: Iterable[int]) -> set[int]:
    """The enumerated ancestor directories of `references`, without the root."""
    found: set[int] = set()
    for reference in references:
        entry = entries.get(reference)
        current = entry.parent_reference if entry is not None else ROOT_REFERENCE
        while current != ROOT_REFERENCE and current in entries and current not in found:
            found.add(current)
            current = entries[current].parent_reference
    return found


def subtree(entries: dict[int, UsnRecord], top: int) -> set[int]:
    """The enumerated references of `top` and everything below it."""
    children: dict[int, list[int]] = {}
    for reference, entry in entries.items():
        children.setdefault(entry.parent_reference, []).append(reference)
    found = {top}
    pending = [top]
    while pending:
        for child in children.get(pending.pop(), []):
            if child not in found:
                found.add(child)
                pending.append(child)
    return found
