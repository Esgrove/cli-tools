# /// script
# requires-python = ">=3.12"
# dependencies = []
# ///
"""
Capture NTFS volume, MFT enumeration, and USN journal data read-only with the ioctls filefindd uses.

The volume is opened with `GENERIC_READ` only,
and the only calls are `FSCTL_GET_NTFS_VOLUME_DATA`, `FSCTL_QUERY_USN_JOURNAL`,
`FSCTL_ENUM_USN_DATA`, and `FSCTL_READ_USN_JOURNAL`, none of which change the volume.
Opening a volume needs administrator rights.
Every call is written as a frame of a capture file, see `ntfs_records.py`.
Capture files hold real file names, so keep them out of the repository and delete them after building fixtures.

Usage:
    python usn_capture.py info C captures/info_C.bin
    python usn_capture.py enumerate C captures/enum_C.bin
    python usn_capture.py journal C captures/usn_C.bin
    python usn_capture.py journal C captures/usn_C_v3.bin --max-version 3
"""

from __future__ import annotations

import argparse
import ctypes
import struct
import sys
from ctypes import wintypes
from pathlib import Path
from typing import Self

from ntfs_records import HEADER_SIZE, write_frame

GENERIC_READ = 0x8000_0000
FILE_SHARE_READ_WRITE_DELETE = 0x7
OPEN_EXISTING = 3
FILE_FLAG_BACKUP_SEMANTICS = 0x0200_0000
INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value

FSCTL_GET_NTFS_VOLUME_DATA = 0x0009_0064
FSCTL_ENUM_USN_DATA = 0x0009_00B3
FSCTL_QUERY_USN_JOURNAL = 0x0009_00F4
FSCTL_READ_USN_JOURNAL = 0x0009_00BB

BUFFER_SIZE = 64 * 1024
NTFS_VOLUME_DATA_SIZE = 128
USN_JOURNAL_DATA_SIZE = 80
LOWEST_RECORD_VERSION = 2

# MFT_ENUM_DATA_V1: start reference, low USN, high USN, minimum and maximum record version, padded to 32 bytes.
MFT_ENUM_DATA = struct.Struct("<QqqHH4x")
# READ_USN_JOURNAL_DATA_V0: start USN, reason mask, return only on close, timeout, bytes to wait for, journal ID.
READ_JOURNAL_DATA_V0 = struct.Struct("<qIIQQQ")
# READ_USN_JOURNAL_DATA_V1 adds the record versions and pads the structure to 48 bytes.
READ_JOURNAL_DATA_V1 = struct.Struct("<qIIQQQHH4x")
ALL_REASONS = 0xFFFF_FFFF
JOURNAL_ID_AND_NEXT_USN = struct.Struct("<Q8xq")

if sys.platform == "win32":
    KERNEL32 = ctypes.WinDLL("kernel32", use_last_error=True)
    KERNEL32.CreateFileW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.HANDLE,
    ]
    KERNEL32.CreateFileW.restype = wintypes.HANDLE
    KERNEL32.DeviceIoControl.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
        wintypes.LPVOID,
    ]
    KERNEL32.DeviceIoControl.restype = wintypes.BOOL
    KERNEL32.CloseHandle.argtypes = [wintypes.HANDLE]
    KERNEL32.CloseHandle.restype = wintypes.BOOL


class VolumeError(Exception):
    """The volume could not be opened."""


class Volume:
    """A volume handle opened for reading, closed when the `with` block ends."""

    def __init__(self, drive_letter: str) -> None:
        """Open the volume of `drive_letter` for reading."""
        path = f"\\\\.\\{drive_letter.upper()}:"
        self.handle = KERNEL32.CreateFileW(
            path,
            GENERIC_READ,
            FILE_SHARE_READ_WRITE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        if self.handle in (None, INVALID_HANDLE_VALUE):
            message = f"Opening {path} failed with error {ctypes.get_last_error()}, run as administrator"
            raise VolumeError(message)

    def __enter__(self) -> Self:
        """Return the open volume."""
        return self

    def __exit__(self, *_exception: object) -> None:
        """Close the volume handle."""
        KERNEL32.CloseHandle(self.handle)

    def control(self, code: int, input_data: bytes, output_size: int) -> tuple[bytes, int, int]:
        """Run one `DeviceIoControl` call and return the output, the bytes returned, and the error code or zero."""
        input_buffer = ctypes.create_string_buffer(input_data, len(input_data)) if input_data else None
        output_buffer = ctypes.create_string_buffer(output_size)
        bytes_returned = wintypes.DWORD(0)
        succeeded = KERNEL32.DeviceIoControl(
            self.handle,
            code,
            input_buffer,
            len(input_data),
            output_buffer,
            output_size,
            ctypes.byref(bytes_returned),
            None,
        )
        error = 0 if succeeded else ctypes.get_last_error()
        returned = bytes_returned.value if succeeded else 0
        return output_buffer.raw, returned, error


def capture_info(drive_letter: str, output: Path) -> None:
    """Capture the NTFS volume data and the USN journal data of a volume as two frames."""
    with Volume(drive_letter) as volume, output.open("wb") as handle:
        for code, size in (
            (FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_SIZE),
            (FSCTL_QUERY_USN_JOURNAL, USN_JOURNAL_DATA_SIZE),
        ):
            data, returned, error = volume.control(code, b"", size)
            write_frame(handle, data, returned, error)
            print(f"{drive_letter}: ioctl {code:#x} returned {returned} bytes, error {error}")


def capture_enumeration(drive_letter: str, output: Path, max_version: int) -> None:
    """Enumerate the MFT like `MftScanner::enumerate_mft_entries`, recording every call."""
    calls = 0
    start_reference = 0
    with Volume(drive_letter) as volume, output.open("wb") as handle:
        while True:
            request = MFT_ENUM_DATA.pack(start_reference, 0, 2**63 - 1, LOWEST_RECORD_VERSION, max_version)
            data, returned, error = volume.control(FSCTL_ENUM_USN_DATA, request, BUFFER_SIZE)
            write_frame(handle, data, returned, error)
            calls += 1
            if error or returned < HEADER_SIZE:
                break
            (start_reference,) = struct.unpack_from("<Q", data, 0)
    print(f"{drive_letter}: {calls} enumeration calls, the last ending with error {error}")


def capture_journal(drive_letter: str, output: Path, start_usn: int, max_version: int) -> None:
    """Read the USN journal from `start_usn` to its end like `UsnMonitor::read_changes`, recording every call."""
    calls = 0
    with Volume(drive_letter) as volume, output.open("wb") as handle:
        journal, returned, error = volume.control(FSCTL_QUERY_USN_JOURNAL, b"", USN_JOURNAL_DATA_SIZE)
        if error or returned < JOURNAL_ID_AND_NEXT_USN.size:
            print(f"{drive_letter}: querying the journal failed with error {error}")
            return
        journal_id, _ = JOURNAL_ID_AND_NEXT_USN.unpack_from(journal, 0)
        current = start_usn
        while True:
            if max_version == LOWEST_RECORD_VERSION:
                request = READ_JOURNAL_DATA_V0.pack(current, ALL_REASONS, 0, 0, 0, journal_id)
            else:
                request = READ_JOURNAL_DATA_V1.pack(
                    current, ALL_REASONS, 0, 0, 0, journal_id, LOWEST_RECORD_VERSION, max_version
                )
            data, returned, error = volume.control(FSCTL_READ_USN_JOURNAL, request, BUFFER_SIZE)
            write_frame(handle, data, returned, error)
            calls += 1
            if error or returned < HEADER_SIZE:
                break
            (next_usn,) = struct.unpack_from("<q", data, 0)
            if next_usn == current:
                break
            current = next_usn
    print(f"{drive_letter}: {calls} journal reads, the last ending with error {error}")


def main() -> None:
    """Parse the command line and run one capture."""
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    for name, help_text in (
        ("info", "Capture the NTFS volume data and the USN journal data"),
        ("enumerate", "Enumerate every MFT entry with FSCTL_ENUM_USN_DATA"),
        ("journal", "Read the USN journal with FSCTL_READ_USN_JOURNAL"),
    ):
        command = commands.add_parser(name, help=help_text)
        command.add_argument("drive", help="Drive letter of the NTFS volume, such as C")
        command.add_argument("output", type=Path, help="Capture file to write")
        if name != "info":
            command.add_argument(
                "-m",
                "--max-version",
                type=int,
                choices=(2, 3),
                default=LOWEST_RECORD_VERSION if name == "journal" else 3,
                help="Highest record version to request",
            )
        if name == "journal":
            command.add_argument(
                "-s",
                "--start",
                type=int,
                default=0,
                help="USN to start reading from, 0 for the oldest record still in the journal",
            )
    arguments = parser.parse_args()
    if sys.platform != "win32":
        parser.error("capturing needs Windows")
    drive_letter = arguments.drive.rstrip(":\\")
    arguments.output.parent.mkdir(parents=True, exist_ok=True)
    try:
        if arguments.command == "info":
            capture_info(drive_letter, arguments.output)
        elif arguments.command == "enumerate":
            capture_enumeration(drive_letter, arguments.output, arguments.max_version)
        else:
            capture_journal(drive_letter, arguments.output, arguments.start, arguments.max_version)
    except VolumeError as error:
        sys.exit(str(error))


if __name__ == "__main__":
    main()
