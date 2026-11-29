"""
Replace the file names of captured records with unrelated names of the same shape.

A name is replaced in place with UTF-16 code units of the same class,
ASCII letters and digits with random ones, other characters with characters of the same script,
and surrogate pairs with emoji, so record lengths, offsets, and padding stay exactly as captured.
Extensions, punctuation, letter case, and unpaired surrogates are kept.
Every original name maps to one replacement, ignoring case,
and no two original names share a replacement,
so equal names stay equal across drives and fixtures, and names in one folder never collide.
"""

from __future__ import annotations

import hashlib
import re
import secrets
import struct
from typing import TYPE_CHECKING

from ntfs_records import parse_record, units_to_text

if TYPE_CHECKING:
    from collections.abc import Iterator

# Names that reveal nothing about the user and that tests or readers rely on.
KEPT_NAMES = frozenset(
    name.casefold()
    for name in (
        "$Recycle.Bin",
        "$RmMetadata",
        "$Txf",
        "$TxfLog",
        "$Tops",
        "System Volume Information",
    )
)
# Names of entries in `$Extend\$Deleted`, the file reference and a hash in hexadecimal.
DELETED_ENTRY_NAME = re.compile(r"[0-9A-F]{24}")
SECURITY_IDENTIFIER_PREFIX = "S-1-5-21-"
RECYCLED_PREFIXES = ("$R", "$I")
LONGEST_EXTENSION = 7

LATIN = "äöåéüñçßøæ"
CYRILLIC = "абвгдежзик"
CJK = "日本語文字画像音楽資料新"
OTHER = "ŁŊƏǅΩЖ"
EMOJI = "🎵😀🚀📁🌲🎬"

LATIN_LAST = 0x24F
CYRILLIC_RANGE = range(0x400, 0x500)
CJK_RANGE = range(0x3000, 0xA000)
HIGH_SURROGATES = range(0xD800, 0xDC00)
LOW_SURROGATES = range(0xDC00, 0xE000)
ASCII_END = 0x80
ASCII_LETTER_CASE_BIT = 0x20


class NameSanitizer:
    """Replace names injectively, remembering every replacement made by this instance."""

    def __init__(self, kept_names: frozenset[str] = KEPT_NAMES, salt: bytes | None = None) -> None:
        """Create a sanitizer that keeps `kept_names` and draws replacements from `salt`, random when None."""
        self.kept_names = kept_names
        self.salt = salt if salt is not None else secrets.token_bytes(16)
        self.replacements: dict[str, tuple[int, ...]] = {}
        self.used: set[str] = set(kept_names)

    def sanitize_record(self, raw: bytes) -> bytes:
        """Return `raw` with its file name replaced, or unchanged for a record that cannot be parsed."""
        record = parse_record(raw)
        if record is None:
            return raw
        units = self.sanitize_units(record.name_units)
        data = bytearray(raw)
        struct.pack_into(f"<{len(units)}H", data, record.name_offset, *units)
        return bytes(data)

    def sanitize_units(self, units: tuple[int, ...]) -> tuple[int, ...]:
        """Return the replacement code units of a name."""
        name = units_to_text(units)
        folded = name.casefold()
        if folded in self.kept_names or DELETED_ENTRY_NAME.fullmatch(name):
            return units
        replacement = self.replacements.get(folded)
        if replacement is None:
            replacement = self.new_replacement(name, units)
            self.replacements[folded] = replacement
        return match_case(units, replacement)

    def new_replacement(self, name: str, units: tuple[int, ...]) -> tuple[int, ...]:
        """Draw a replacement for `name` that no other name has received."""
        kept_prefix = 0
        if name.startswith(SECURITY_IDENTIFIER_PREFIX):
            kept_prefix = len(SECURITY_IDENTIFIER_PREFIX)
        elif name.startswith(RECYCLED_PREFIXES):
            kept_prefix = len(RECYCLED_PREFIXES[0])
        attempt = 0
        while True:
            seed = self.salt + name.casefold().encode("utf-8", "surrogatepass") + attempt.to_bytes(4, "little")
            candidate = units[:kept_prefix] + scramble(units[kept_prefix:], seed)
            folded = units_to_text(candidate).casefold()
            if folded not in self.used:
                self.used.add(folded)
                return candidate
            attempt += 1


def random_bytes(seed: bytes) -> Iterator[int]:
    """Yield an endless deterministic byte stream derived from `seed`."""
    counter = 0
    while True:
        yield from hashlib.sha256(seed + counter.to_bytes(4, "little")).digest()
        counter += 1


def extension_start(units: tuple[int, ...]) -> int:
    """Return the index of the extension dot of a short alphanumeric ASCII extension, or the length."""
    for index in range(len(units) - 1, max(-1, len(units) - LONGEST_EXTENSION - 1), -1):
        if units[index] == ord("."):
            extension = units[index + 1 :]
            if all(unit < ASCII_END and chr(unit).isalnum() for unit in extension):
                return index
            break
    return len(units)


def scramble(units: tuple[int, ...], seed: bytes) -> tuple[int, ...]:
    """Replace each code unit before the extension with a random one of the same class."""
    stream = random_bytes(seed)
    end = extension_start(units)
    output: list[int] = []
    index = 0
    while index < len(units):
        unit = units[index]
        if index >= end:
            output.append(unit)
        elif ord("a") <= unit <= ord("z"):
            output.append(ord("a") + next(stream) % 26)
        elif ord("A") <= unit <= ord("Z"):
            output.append(ord("A") + next(stream) % 26)
        elif ord("0") <= unit <= ord("9"):
            output.append(ord("0") + next(stream) % 10)
        elif unit < ASCII_END:
            output.append(unit)
        elif unit in HIGH_SURROGATES and index + 1 < len(units) and units[index + 1] in LOW_SURROGATES:
            emoji = EMOJI[next(stream) % len(EMOJI)].encode("utf-16-le")
            output.extend(struct.unpack("<2H", emoji))
            index += 1
        elif unit in HIGH_SURROGATES or unit in LOW_SURROGATES:
            # An unpaired surrogate stays unpaired, so malformed UTF-16 survives sanitizing.
            output.append(unit)
        else:
            pool = script_pool(unit)
            output.append(ord(pool[next(stream) % len(pool)]))
        index += 1
    return tuple(output)


def script_pool(unit: int) -> str:
    """Return the replacement characters for a non-ASCII code unit outside the surrogates."""
    if unit <= LATIN_LAST:
        return LATIN
    if unit in CYRILLIC_RANGE:
        return CYRILLIC
    if unit in CJK_RANGE:
        return CJK
    return OTHER


def is_ascii_letter(unit: int) -> bool:
    """Return whether `unit` is an ASCII letter."""
    return ord("A") <= unit <= ord("Z") or ord("a") <= unit <= ord("z")


def match_case(source: tuple[int, ...], replacement: tuple[int, ...]) -> tuple[int, ...]:
    """Give each ASCII letter of `replacement` the case of the letter at the same position of `source`."""
    matched = []
    for original, replaced in zip(source, replacement, strict=True):
        if is_ascii_letter(original) and is_ascii_letter(replaced):
            uppercase = original < ord("a")
            matched.append(replaced & ~ASCII_LETTER_CASE_BIT if uppercase else replaced | ASCII_LETTER_CASE_BIT)
        else:
            matched.append(replaced)
    return tuple(matched)
