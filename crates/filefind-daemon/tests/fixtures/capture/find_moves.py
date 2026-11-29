# /// script
# requires-python = ">=3.12"
# dependencies = []
# ///
"""
Find moved media files and folders in journal captures, to choose the selections of `fixtures.toml`.

Same-drive moves are a rename whose new name has another parent than the old name.
Cross-drive moves are a folder created on one drive whose every entry is deleted under the same names on another.
The report lists file references, counts, and depths, never names, so it can be shared.

Usage:
    python find_moves.py --captures captures G M S
"""

from __future__ import annotations

import argparse
from collections import Counter
from pathlib import Path
from typing import TYPE_CHECKING

from ntfs_records import (
    USN_REASON_CLOSE,
    USN_REASON_FILE_CREATE,
    USN_REASON_FILE_DELETE,
    USN_REASON_RENAME_NEW_NAME,
    USN_REASON_RENAME_OLD_NAME,
    UsnRecord,
    capture_records,
)

if TYPE_CHECKING:
    from collections.abc import Iterable

MEDIA_KINDS = {
    "video": {"mkv", "mp4", "avi", "mov", "m4v", "wmv", "ts", "webm", "mpg", "m2ts"},
    "audio": {"mp3", "flac", "wav", "m4a", "aac", "ogg", "aiff", "opus"},
    "photo": {"jpg", "jpeg", "png", "heic", "cr2", "cr3", "nef", "arw", "dng", "gif", "webp", "tif", "tiff"},
    "document": {"pdf", "docx", "doc", "xlsx", "txt", "md", "epub", "odt"},
}
# The reference of `$Extend\$Deleted`, where POSIX deletes move entries first.
DELETED_DIRECTORY = 29
EXAMPLES_PER_KIND = 5


def kind(record: UsnRecord) -> str:
    """Classify a record as a folder, a media kind by extension, or other."""
    if record.is_directory:
        return "folder"
    extension = record.name.rsplit(".", 1)[-1].casefold() if "." in record.name else ""
    return next((label for label, extensions in MEDIA_KINDS.items() if extension in extensions), "other")


def descendants(records: Iterable[UsnRecord], top: int, reasons: int) -> tuple[set[int], int]:
    """Return the references that arrive below `top` with any of `reasons`, and the deepest level reached."""
    parent_of: dict[int, int] = {}
    for record in records:
        if record.has_reason(reasons):
            parent_of.setdefault(record.file_reference, record.parent_reference)
    members: set[int] = set()
    deepest = 0
    for reference, parent in parent_of.items():
        depth = 1
        current = parent
        while current != top and current in parent_of and depth <= len(parent_of):
            current = parent_of[current]
            depth += 1
        if current == top and reference != top:
            members.add(reference)
            deepest = max(deepest, depth)
    return members, deepest


def same_drive_moves(drive: str, records: list[UsnRecord]) -> None:
    """Print the moves within one drive by kind, with example references."""
    old_parents: dict[int, int] = {}
    counts: Counter[str] = Counter()
    examples: dict[str, list[str]] = {}
    for record in records:
        if record.has_reason(USN_REASON_RENAME_OLD_NAME):
            old_parents[record.file_reference] = record.parent_reference
        elif record.has_reason(USN_REASON_RENAME_NEW_NAME) and not record.has_reason(USN_REASON_CLOSE):
            old_parent = old_parents.pop(record.file_reference, None)
            if old_parent in (None, record.parent_reference) or record.parent_reference == DELETED_DIRECTORY:
                continue
            label = kind(record)
            counts[label] += 1
            if len(examples.setdefault(label, [])) < EXAMPLES_PER_KIND:
                examples[label].append(f"{record.file_reference} ({old_parent} -> {record.parent_reference})")
    for label, count in counts.most_common():
        print(f"{drive}: {count} {label} moves within the drive, for example {', '.join(examples[label])}")


def cross_drive_folders(journals: dict[str, list[UsnRecord]]) -> None:
    """Print folders created on one drive whose entries were all deleted under the same names on another."""
    for target, records in journals.items():
        created = [record for record in records if record.is_directory and record.has_reason(USN_REASON_FILE_CREATE)]
        tops = {record.file_reference: record for record in created}
        names = {record.file_reference: record.name.casefold() for record in records}
        for source, source_records in journals.items():
            if source == target:
                continue
            deleted = Counter(
                record.name.casefold() for record in source_records if record.has_reason(USN_REASON_FILE_DELETE)
            )
            for top, record in tops.items():
                if not deleted[record.name.casefold()]:
                    continue
                members, deepest = descendants(records, top, USN_REASON_FILE_CREATE | USN_REASON_RENAME_NEW_NAME)
                if members and all(deleted[names[member]] for member in members):
                    print(
                        f"{source} -> {target}: folder {top} in {record.parent_reference}, "
                        f"{len(members)} entries, {deepest} levels deep"
                    )


def main() -> None:
    """Parse the command line and report the moves of each drive."""
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("-c", "--captures", type=Path, required=True, help="Directory of the capture files")
    parser.add_argument("drives", nargs="+", help="Drive letters whose usn_<drive>.bin journal captures to read")
    arguments = parser.parse_args()
    journals = {
        drive.upper(): capture_records(arguments.captures / f"usn_{drive.upper()}.bin") for drive in arguments.drives
    }
    for drive, records in journals.items():
        same_drive_moves(drive, records)
    cross_drive_folders(journals)


if __name__ == "__main__":
    main()
