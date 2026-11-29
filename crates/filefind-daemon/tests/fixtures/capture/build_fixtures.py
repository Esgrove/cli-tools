# /// script
# requires-python = ">=3.12"
# dependencies = []
# ///
"""
Build the sanitized filefind-daemon test fixtures from capture files.

`fixtures.toml` lists every fixture with the capture it comes from and how its records are selected.
All fixtures of one run share one name sanitizer,
so a name that appears in several fixtures, such as a folder moved between drives, gets the same replacement.

Usage:
    python build_fixtures.py --captures captures
    python build_fixtures.py --captures captures --only usn_m_video_moves.bin mft_enum_m_videos.bin
"""

from __future__ import annotations

import argparse
import struct
import sys
import tomllib
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Any

from ntfs_records import (
    FIRST_USER_REFERENCE,
    HEADER_SIZE,
    ROOT_REFERENCE,
    USN_REASON_FILE_CREATE,
    USN_REASON_FILE_DELETE,
    USN_REASON_RENAME_NEW_NAME,
    UsnRecord,
    ancestors,
    capture_buffers,
    capture_records,
    enumerated_entries,
    read_frames,
    resolve_path,
    split_records,
    subtree,
    write_fixture,
)
from sanitize import KEPT_NAMES, NameSanitizer

if TYPE_CHECKING:
    from collections.abc import Callable, Iterable

SCRIPT_DIRECTORY = Path(__file__).resolve().parent
DEFAULT_SPEC = SCRIPT_DIRECTORY / "fixtures.toml"
DEFAULT_OUTPUT = SCRIPT_DIRECTORY.parent
BUFFER_LIMIT = 64 * 1024
# References of the `$Extend` directory and of `$Extend\$Deleted`, which enumeration never returns.
METADATA_PARENTS = (11, 29)
JOURNAL_DATA_FRAME = 1

FILE_ATTRIBUTE_HIDDEN = 0x2
FILE_ATTRIBUTE_SYSTEM = 0x4
FILE_ATTRIBUTE_SPARSE = 0x200
FILE_ATTRIBUTE_REPARSE_POINT = 0x400
FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS = 0x40_0000
HIGH_SURROGATES = range(0xD800, 0xDC00)
LOW_SURROGATES = range(0xDC00, 0xE000)
ASCII_END = 0x80
SHORT_NAME_LENGTH = 12


def has_unpaired_surrogate(units: tuple[int, ...]) -> bool:
    """Return whether a name has a surrogate code unit without its pair."""
    index = 0
    while index < len(units):
        if units[index] in HIGH_SURROGATES and index + 1 < len(units) and units[index + 1] in LOW_SURROGATES:
            index += 2
            continue
        if units[index] in HIGH_SURROGATES or units[index] in LOW_SURROGATES:
            return True
        index += 1
    return False


# Record features that MFT samples pick examples of.
FEATURES: dict[str, Callable[[UsnRecord], bool]] = {
    "supplementary_plane": lambda record: any(unit in HIGH_SURROGATES for unit in record.name_units),
    "non_ascii": lambda record: any(unit >= ASCII_END for unit in record.name_units),
    "unpaired_surrogate": lambda record: has_unpaired_surrogate(record.name_units),
    "cloud_placeholder": lambda record: bool(record.attributes & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS),
    "reparse_point": lambda record: bool(record.attributes & FILE_ATTRIBUTE_REPARSE_POINT),
    "sparse": lambda record: (
        bool(record.attributes & FILE_ATTRIBUTE_SPARSE) and not record.attributes & FILE_ATTRIBUTE_REPARSE_POINT
    ),
    "hidden_system": lambda record: (
        record.attributes & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM)
        == FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM
    ),
    "short_name": lambda record: "~" in record.name and len(record.name) <= SHORT_NAME_LENGTH,
}


@dataclass
class BuildContext:
    """Where captures are read from and the sanitizer every fixture of the run shares."""

    captures: Path
    sanitizer: NameSanitizer
    used_captures: set[str] = field(default_factory=set)

    def capture(self, name: str) -> Path:
        """Return the path of a capture file, which must exist."""
        path = self.captures / name
        if not path.is_file():
            message = f"Missing capture {path}"
            raise FileNotFoundError(message)
        self.used_captures.add(name)
        return path


def sanitized_buffer(header: bytes, records: Iterable[bytes], sanitizer: NameSanitizer) -> bytes:
    """Join a buffer header and sanitized records."""
    return header + b"".join(sanitizer.sanitize_record(raw) for raw in records)


def pack_records(
    records: list[UsnRecord], header: Callable[[UsnRecord], bytes], sanitizer: NameSanitizer
) -> list[bytes]:
    """Pack records into buffers of at most 64 KiB, each headed by `header` of its last record."""
    buffers: list[bytes] = []
    pending: list[UsnRecord] = []
    size = HEADER_SIZE
    for record in records:
        if pending and size + record.length > BUFFER_LIMIT:
            buffers.append(sanitized_buffer(header(pending[-1]), (item.raw for item in pending), sanitizer))
            pending = []
            size = HEADER_SIZE
        pending.append(record)
        size += record.length
    if pending:
        buffers.append(sanitized_buffer(header(pending[-1]), (item.raw for item in pending), sanitizer))
    return buffers


def next_usn_header(record: UsnRecord) -> bytes:
    """The journal read header after `record`: the USN of the record that would follow it."""
    return struct.pack("<q", record.usn + record.length)


def next_reference_header(record: UsnRecord) -> bytes:
    """The enumeration header after `record`: the next start file reference."""
    return struct.pack("<Q", record.file_reference + 1)


def journal_reads(context: BuildContext, spec: dict[str, Any]) -> list[bytes]:
    """Whole journal reads, selected by their index among the successful reads, with sanitized names."""
    buffers = capture_buffers(context.capture(spec["capture"]))
    selected = [buffers[index] for index in spec["reads"]]
    return [sanitized_buffer(buffer[:HEADER_SIZE], split_records(buffer), context.sanitizer) for buffer in selected]


def journal_records(context: BuildContext, spec: dict[str, Any]) -> list[bytes]:
    """Every journal record of the listed references, optionally only inside the listed USN ranges."""
    references = set(spec["references"])
    ranges = [range(start, end + 1) for start, end in spec.get("usn_ranges", [])]
    records = [
        record
        for record in capture_records(context.capture(spec["capture"]))
        if record.file_reference in references and (not ranges or any(record.usn in usns for usns in ranges))
    ]
    return pack_records(records, next_usn_header, context.sanitizer)


def journal_copy(context: BuildContext, spec: dict[str, Any]) -> list[bytes]:
    """Every journal record of a folder and everything created or moved into it, as a copy writes them."""
    records = capture_records(context.capture(spec["capture"]))
    members = {spec["top"]}
    added = True
    while added:
        added = False
        for record in records:
            arrived = record.has_reason(USN_REASON_FILE_CREATE | USN_REASON_RENAME_NEW_NAME)
            if arrived and record.parent_reference in members and record.file_reference not in members:
                members.add(record.file_reference)
                added = True
    selected = [record for record in records if record.file_reference in members]
    return pack_records(selected, next_usn_header, context.sanitizer)


def journal_delete(context: BuildContext, spec: dict[str, Any]) -> list[bytes]:
    """The delete records of a folder and of everything deleted below it."""
    deletes = [
        record
        for record in capture_records(context.capture(spec["capture"]))
        if record.has_reason(USN_REASON_FILE_DELETE)
    ]
    members = {spec["top"]}
    added = True
    while added:
        added = False
        for record in deletes:
            if record.parent_reference in members and record.file_reference not in members:
                members.add(record.file_reference)
                added = True
    selected = [record for record in deletes if record.file_reference in members]
    return pack_records(selected, next_usn_header, context.sanitizer)


def journal_info(context: BuildContext, spec: dict[str, Any]) -> list[bytes]:
    """The `USN_JOURNAL_DATA` returned by `FSCTL_QUERY_USN_JOURNAL` for each listed volume."""
    buffers = []
    for name in spec["captures"]:
        frame = list(read_frames(context.capture(name)))[JOURNAL_DATA_FRAME]
        if frame.error:
            message = f"{name} has no journal data, error {frame.error}"
            raise ValueError(message)
        buffers.append(frame.data)
    return buffers


def mft_trees(context: BuildContext, spec: dict[str, Any]) -> list[bytes]:
    """Enumeration records of folder trees and single entries, with every ancestor folder."""
    entries = enumerated_entries(context.capture(spec["capture"]))
    selected: set[int] = set(spec.get("references", []))
    for top in spec.get("tops", []):
        selected |= subtree(entries, top)
    selected = {reference for reference in selected if reference in entries}
    selected |= ancestors(entries, selected)
    records = [entries[reference] for reference in sorted(selected)]
    return pack_records(records, next_reference_header, context.sanitizer)


def mft_sample(context: BuildContext, spec: dict[str, Any]) -> list[bytes]:
    """Enumeration records of the root folder, chosen root folder trees, metadata entries, and feature examples."""
    entries = {
        reference: record
        for reference, record in enumerated_entries(context.capture(spec["capture"])).items()
        if reference >= FIRST_USER_REFERENCE and record.name_units
    }
    excluded = tuple(prefix.casefold() for prefix in spec.get("exclude_prefixes", []))
    paths = {reference: resolve_path(entries, reference) for reference in entries}

    def allowed(reference: int) -> bool:
        path = paths[reference]
        return path is None or not path.casefold().startswith(excluded)

    selected = {reference for reference, record in entries.items() if record.parent_reference == ROOT_REFERENCE}
    selected |= {reference for reference, record in entries.items() if record.parent_reference in METADATA_PARENTS}
    for name, limit in spec.get("subtree_limits", {}).items():
        tops = [
            reference
            for reference, record in entries.items()
            if record.parent_reference == ROOT_REFERENCE and record.name.casefold() == name.casefold()
        ]
        for top in tops:
            selected |= set(sorted(subtree(entries, top))[:limit])
    for feature, limit in spec.get("features", {}).items():
        matches = [
            reference for reference in sorted(entries) if allowed(reference) and FEATURES[feature](entries[reference])
        ]
        selected |= set(matches[:limit])
    for count in [spec.get("longest_names", 0)]:
        longest = sorted(
            (reference for reference in entries if allowed(reference)), key=lambda key: -len(entries[key].name_units)
        )
        selected |= set(longest[:count])
    selected = {reference for reference in selected if allowed(reference)}
    selected |= ancestors(entries, selected)
    records = [entries[reference] for reference in sorted(selected)]
    return pack_records(records, next_reference_header, context.sanitizer)


BUILDERS: dict[str, Callable[[BuildContext, dict[str, Any]], list[bytes]]] = {
    "journal-reads": journal_reads,
    "journal-records": journal_records,
    "journal-copy": journal_copy,
    "journal-delete": journal_delete,
    "journal-info": journal_info,
    "mft-trees": mft_trees,
    "mft-sample": mft_sample,
}


def main() -> None:
    """Parse the command line, then build the fixtures of the spec."""
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("-c", "--captures", type=Path, required=True, help="Directory of the capture files")
    parser.add_argument("-s", "--spec", type=Path, default=DEFAULT_SPEC, help="Fixture spec file")
    parser.add_argument("-o", "--output", type=Path, default=DEFAULT_OUTPUT, help="Directory to write the fixtures to")
    parser.add_argument("-n", "--only", nargs="+", default=[], help="Build only these fixture files")
    arguments = parser.parse_args()

    spec = tomllib.loads(arguments.spec.read_text(encoding="utf-8"))
    kept_names = KEPT_NAMES | {name.casefold() for name in spec.get("settings", {}).get("kept_names", [])}
    context = BuildContext(arguments.captures, NameSanitizer(frozenset(kept_names)))
    fixtures = [fixture for fixture in spec["fixture"] if not arguments.only or fixture["file"] in arguments.only]
    unknown = set(arguments.only) - {fixture["file"] for fixture in fixtures}
    if unknown:
        parser.error(f"not in the spec: {', '.join(sorted(unknown))}")
    arguments.output.mkdir(parents=True, exist_ok=True)
    for fixture in fixtures:
        try:
            buffers = BUILDERS[fixture["kind"]](context, fixture)
        except (FileNotFoundError, ValueError, IndexError) as error:
            sys.exit(f"{fixture['file']}: {error}")
        path = arguments.output / fixture["file"]
        write_fixture(path, buffers)
        records = sum(len(list(split_records(buffer))) for buffer in buffers)
        print(f"{path.name}: {len(buffers)} buffers, {records} records, {path.stat().st_size} bytes")


if __name__ == "__main__":
    main()
