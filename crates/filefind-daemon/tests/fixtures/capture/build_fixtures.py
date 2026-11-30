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
import json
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
    USN_REASON_RENAME_OLD_NAME,
    VERSION_2_MINIMUM_LENGTH,
    VERSION_3_MINIMUM_LENGTH,
    UsnRecord,
    ancestors,
    capture_buffers,
    capture_records,
    enumerated_entries,
    read_frames,
    resolve_path,
    split_records,
    subtree,
    units_to_text,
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
# NTFS timestamps count 100 nanosecond intervals.
FILETIME_PER_SECOND = 10_000_000
VIDEO_EXTENSIONS = ["mp4", "mkv", "avi", "mov", "m4v", "wmv", "webm"]

FILE_ATTRIBUTE_HIDDEN = 0x2
FILE_ATTRIBUTE_SYSTEM = 0x4
FILE_ATTRIBUTE_SPARSE = 0x200
FILE_ATTRIBUTE_REPARSE_POINT = 0x400
FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS = 0x40_0000
HIGH_SURROGATES = range(0xD800, 0xDC00)
LOW_SURROGATES = range(0xDC00, 0xE000)
ASCII_END = 0x80
SHORT_NAME_LENGTH = 12
VERSION_3_MAJOR_VERSION = 3
# Journal USNs advance by the on-disk V2 record size, which is 16 bytes shorter than an expanded V3 record.
VERSION_3_HEADER_DELTA = VERSION_3_MINIMUM_LENGTH - VERSION_2_MINIMUM_LENGTH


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
    stored_length = (
        record.length - VERSION_3_HEADER_DELTA if record.major_version == VERSION_3_MAJOR_VERSION else record.length
    )
    return struct.pack("<q", record.usn + stored_length)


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


def window_records(context: BuildContext, capture: str, window_minutes: int | None) -> list[UsnRecord]:
    """The journal records of a capture, only those of the last `window_minutes` before its end when given."""
    records = capture_records(context.capture(capture))
    if not records or window_minutes is None:
        return records
    end = records[-1].timestamp
    return [record for record in records if end - record.timestamp < window_minutes * 60 * FILETIME_PER_SECOND]


def has_extension(name: str, extensions: list[str]) -> bool:
    """Return whether `name` ends with one of the `extensions`, ignoring case."""
    return "." in name and name.rsplit(".", 1)[-1].casefold() in extensions


def file_name(path: str) -> str:
    """The last component of a watcher event path."""
    return path.replace("/", "\\").rsplit("\\", 1)[-1]


def read_watch_events(path: Path) -> list[dict[str, Any]]:
    """The events of a watcher capture written by the `watch_capture` example."""
    with path.open(encoding="utf-8") as handle:
        return [json.loads(line) for line in handle if line.strip()]


def moved_names(context: BuildContext, spec: dict[str, Any], *, arriving: bool) -> set[str]:
    """Names of files that arrive on, or leave, the other side of a move, folded to lower case."""
    extensions = spec.get("extensions", VIDEO_EXTENSIONS)
    other = spec["other"]
    if other.endswith(".jsonl"):
        kind = "create" if arriving else "remove"
        return {
            file_name(path).casefold()
            for event in read_watch_events(context.capture(other))
            if event["kind"] == kind
            for path in event["paths"]
            if has_extension(file_name(path), extensions)
        }
    reason = USN_REASON_FILE_CREATE if arriving else USN_REASON_FILE_DELETE
    return {
        record.name.casefold()
        for record in window_records(context, other, spec.get("window_minutes"))
        if record.has_reason(reason) and has_extension(record.name, extensions)
    }


def journal_moved_files(context: BuildContext, spec: dict[str, Any]) -> list[bytes]:
    """
    Every journal record of the files moved between this drive and `other`, matched by name.

    The source side holds the files deleted here and created on the other side,
    and the target side the files created here and deleted on the other side.
    """
    extensions = spec.get("extensions", VIDEO_EXTENSIONS)
    records = window_records(context, spec["capture"], spec.get("window_minutes"))
    leaving = spec["side"] == "source"
    reason = USN_REASON_FILE_DELETE if leaving else USN_REASON_FILE_CREATE
    own = {
        record.name.casefold(): record.file_reference
        for record in records
        if record.has_reason(reason) and has_extension(record.name, extensions)
    }
    matched = sorted(set(own) & moved_names(context, spec, arriving=leaving))
    references = {own[name] for name in matched[: spec.get("limit", len(matched))]}
    selected = [record for record in records if record.file_reference in references]
    return pack_records(selected, next_usn_header, context.sanitizer)


def journal_renamed_files(context: BuildContext, spec: dict[str, Any]) -> list[bytes]:
    """Every journal record of the first `limit` files renamed within their folder, in journal order."""
    extensions = spec.get("extensions", VIDEO_EXTENSIONS)
    records = window_records(context, spec["capture"], spec.get("window_minutes"))
    old_parents: dict[int, int] = {}
    renamed: list[int] = []
    for record in records:
        if record.has_reason(USN_REASON_RENAME_OLD_NAME) and has_extension(record.name, extensions):
            old_parents[record.file_reference] = record.parent_reference
        elif (
            record.has_reason(USN_REASON_RENAME_NEW_NAME)
            and old_parents.get(record.file_reference) == record.parent_reference
            and record.file_reference not in renamed
        ):
            renamed.append(record.file_reference)
    references = set(renamed[: spec.get("limit", len(renamed))])
    selected = [record for record in records if record.file_reference in references]
    return pack_records(selected, next_usn_header, context.sanitizer)


def sanitize_path(sanitizer: NameSanitizer, path: str) -> str:
    """Sanitize every component of a watcher event path except the drive."""
    drive, *components = path.replace("/", "\\").split("\\")
    sanitized = []
    for component in components:
        units = struct.unpack(
            f"<{len(component.encode('utf-16-le', 'surrogatepass')) // 2}H",
            component.encode("utf-16-le", "surrogatepass"),
        )
        sanitized.append(units_to_text(sanitizer.sanitize_units(units)) if component else component)
    return "\\".join([drive, *sanitized])


def watcher_events(context: BuildContext, spec: dict[str, Any]) -> str:
    """Watcher events as JSON lines, a contiguous slice or the events of files that moved here, with sanitized paths."""
    events = read_watch_events(context.capture(spec["capture"]))
    if "event_range" in spec:
        start, end = spec["event_range"]
        selected = events[start:end]
    else:
        names = moved_names(context, spec, arriving=False)
        selected = [event for event in events if any(file_name(path).casefold() in names for path in event["paths"])]
    selected = [event for event in selected if event["kind"] != "error"]
    if not selected:
        message = "no watcher events selected"
        raise ValueError(message)
    first = selected[0]["milliseconds"]
    lines = [
        json.dumps(
            {
                "milliseconds": event["milliseconds"] - first,
                "kind": event["kind"],
                "paths": [sanitize_path(context.sanitizer, path) for path in event["paths"]],
                "need_rescan": event.get("need_rescan", False),
            },
            ensure_ascii=False,
        )
        for event in selected
    ]
    return "\n".join(lines) + "\n"


BUILDERS: dict[str, Callable[[BuildContext, dict[str, Any]], list[bytes] | str]] = {
    "journal-reads": journal_reads,
    "journal-records": journal_records,
    "journal-copy": journal_copy,
    "journal-delete": journal_delete,
    "journal-info": journal_info,
    "journal-moved-files": journal_moved_files,
    "journal-renamed-files": journal_renamed_files,
    "mft-trees": mft_trees,
    "mft-sample": mft_sample,
    "watcher-events": watcher_events,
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
            content = BUILDERS[fixture["kind"]](context, fixture)
        except (FileNotFoundError, ValueError, IndexError) as error:
            sys.exit(f"{fixture['file']}: {error}")
        path = arguments.output / fixture["file"]
        if isinstance(content, str):
            path.write_text(content, encoding="utf-8", newline="\n")
            print(f"{path.name}: {content.count(chr(10))} events, {path.stat().st_size} bytes")
            continue
        write_fixture(path, content)
        records = sum(len(list(split_records(buffer))) for buffer in content)
        print(f"{path.name}: {len(content)} buffers, {records} records, {path.stat().st_size} bytes")


if __name__ == "__main__":
    main()
