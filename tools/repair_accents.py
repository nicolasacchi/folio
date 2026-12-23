#!/usr/bin/env python3
"""Find and repair Italian EPUBs whose accented letters are wrong.

Some EPUBs were made from Western European text (Windows-1252) that a program
read as Central European (ISO 8859-2): "perciò" became "perciň", "più" became
"piů", «quote» became "Ťquoteť". Every such letter still stands for exactly one
byte of the original, so the text can be put right letter by letter.

    repair_accents.py PATH...                         list them, change nothing
    repair_accents.py --apply --backup DIR PATH...    repair them

PATH is an EPUB or a directory to search. The original of every repaired file
is first copied under DIR (which must be outside the searched directories), at
its full path. Repaired paths go to standard output, one per line, everything
else to standard error, so the output can be handed to Folio:

    ... | bin/rails library:refresh

A book counts as wrong when it has whole Italian words in their wrong spelling,
of at least two kinds, and hardly any rightly spelled accented letter. A book
that merely has Czech or Croatian names in it has neither. Inside a wrong book,
a page that is right already is left as it is.
"""
from __future__ import annotations

import argparse
import multiprocessing
import os
import re
import shutil
import sys
import tempfile
import zipfile
import zlib
from pathlib import Path

TEXT = (".xhtml", ".html", ".htm", ".xml", ".ncx", ".opf")

WRONG_WORDS = re.compile(
    r"\b(?:č|cioč|perchč|poichč|piů|virtů|gioventů|cosě|lě|sě|puň|perň|ciň|dŕ|lŕ|giŕ|sarŕ|etŕ|metŕ"
    r"|cittŕ|realtŕ|veritŕ|libertŕ)\b",
    re.IGNORECASE,
)
# Often filled in from a catalogue, so right even in a wrong page.
TITLE = re.compile(r"<title>.*?</title>", re.DOTALL)
WRONG_LETTERS = frozenset("ŕčěňůŔČĚŇŮ")
RIGHT_LETTERS = frozenset("àèìòùÀÈÌÒÙ")

# Letters it takes to be sure, and how many wrong ones there must be for each
# right one.
MIN_WRONG = 5
WRONG_PER_RIGHT = 10


def repair_table() -> dict[int, str]:
    """What each wrongly read letter was: its ISO 8859-2 byte in Windows-1252."""
    table = {}
    for byte in range(0x80, 0x100):
        raw = bytes([byte])
        try:
            wrong, right = raw.decode("iso8859_2"), raw.decode("cp1252")
        except UnicodeDecodeError:
            continue  # no such character in Windows-1252
        if wrong != right:
            table[ord(wrong)] = right
    return table


REPAIR = repair_table()


def letters(text: str) -> tuple[int, int]:
    """How many wrong and how many right accented letters, the title aside."""
    text = TITLE.sub("", text)
    return sum(c in WRONG_LETTERS for c in text), sum(c in RIGHT_LETTERS for c in text)


def mostly_wrong(wrong: int, right: int) -> bool:
    return wrong >= right * WRONG_PER_RIGHT


def texts(archive: zipfile.ZipFile) -> dict[str, str]:
    found = {}
    for info in archive.infolist():
        if not info.filename.lower().endswith(TEXT) or info.filename.startswith("META-INF/"):
            continue
        try:
            found[info.filename] = archive.read(info).decode("utf-8")
        except UnicodeDecodeError:
            pass  # another encoding: these letters cannot have come from it
    return found


def repairs(path: str) -> dict[str, str]:
    """The pages to change and their right text; empty for a book that is fine."""
    with zipfile.ZipFile(path) as archive:
        pages = texts(archive)
    kinds = {word.lower() for text in pages.values() for word in WRONG_WORDS.findall(text)}
    if len(kinds) < 2:
        return {}
    counts = {name: letters(text) for name, text in pages.items()}
    wrong, right = (sum(count[i] for count in counts.values()) for i in (0, 1))
    if wrong < MIN_WRONG or not mostly_wrong(wrong, right):
        return {}
    changed = {}
    for name, text in pages.items():
        if mostly_wrong(*counts[name]):
            repaired = text.translate(REPAIR)
            if repaired != text:
                changed[name] = repaired
    return changed


def write(path: str, changed: dict[str, str], backup: Path) -> None:
    kept = backup / Path(path).relative_to("/")
    if kept.exists():
        raise FileExistsError(f"{kept} is already there: this file was repaired before")
    kept.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(path, kept)

    # Beside the original, so that the last step is one rename: other hard
    # links to the original keep the original.
    handle, staging = tempfile.mkstemp(prefix=".repair-", suffix=".epub", dir=os.path.dirname(path))
    os.close(handle)
    try:
        with zipfile.ZipFile(path) as old, zipfile.ZipFile(staging, "w") as new:
            for info in old.infolist():  # in order: "mimetype" must stay first
                data = changed[info.filename].encode("utf-8") if info.filename in changed else old.read(info)
                new.writestr(info, data, compress_type=info.compress_type)
        with zipfile.ZipFile(staging) as new:
            if new.testzip() is not None:
                raise zipfile.BadZipFile("the repaired copy is damaged")
        shutil.copymode(path, staging)
        os.replace(staging, path)
    finally:
        if os.path.exists(staging):
            os.unlink(staging)


def look(path: str) -> tuple[str, dict[str, str] | str]:
    try:
        return path, repairs(path)
    except (OSError, zipfile.BadZipFile, zlib.error, EOFError, NotImplementedError, RuntimeError, ValueError) as error:
        return path, f"{type(error).__name__}: {error}"


def epubs(paths: list[str]) -> list[str]:
    found = []
    for path in map(os.path.abspath, paths):
        if os.path.isfile(path):
            found.append(path)
            continue
        for directory, _, names in os.walk(path):
            found += [os.path.join(directory, n) for n in names if n.lower().endswith(".epub") and n[0] != "."]
    return found


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("paths", nargs="+", metavar="PATH")
    parser.add_argument("--apply", action="store_true", help="repair the files (default: only list them)")
    parser.add_argument("--backup", type=Path, metavar="DIR", help="where the originals are kept")
    parser.add_argument("--jobs", type=int, default=4, help="files read at the same time (default 4)")
    args = parser.parse_args()
    if args.apply and args.backup is None:
        parser.error("--apply needs --backup DIR")
    if args.backup:
        args.backup = args.backup.resolve()
        for path in args.paths:
            if args.backup.is_relative_to(Path(path).resolve()):
                parser.error(f"--backup must be outside {path}")

    found = epubs(args.paths)
    note = lambda text: print(text, file=sys.stderr)
    wrong = unreadable = 0
    with multiprocessing.Pool(args.jobs) as pool:
        for path, result in pool.imap_unordered(look, found, chunksize=8):
            if isinstance(result, str):
                unreadable += 1
                note(f"cannot read {path}: {result}")
            elif result:
                wrong += 1
                if args.apply:
                    write(path, result, args.backup)
                note(f"{'repaired' if args.apply else 'wrong'}: {len(result)} pages in {path}")
                print(path, flush=True)
    note(f"{len(found)} EPUBs looked at, {wrong} {'repaired' if args.apply else 'with wrong letters'}, "
         f"{unreadable} unreadable")
    return 0


if __name__ == "__main__":
    sys.exit(main())
