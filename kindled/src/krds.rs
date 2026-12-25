//! The reader application's position file, `<stem>.sdr/<stem>.azw3f`: which
//! page a book was left on. It is a KRDS blob ("Kindle reader data store"),
//! the container of the sidecars on this firmware:
//!
//! ```text
//! 00 00 00 00 00 1A B1 26          magic
//! 02 <i64 = 1>                     version
//! 01 <i32>                         how many objects follow
//! FE 00 <u16 len> <name> values FF an object; objects nest
//! ```
//!
//! A value is a tag and its payload, everything big-endian. The Paperwhite 12
//! writes six objects; two of them hold a page, as decimal digits that count
//! the bytes of the book's text:
//!
//! ```text
//! lpr (last page read)      i8 2, string of digits, i64 milliseconds
//! fpr (furthest page read)  string of digits, i64 -1, i64 -1, "", ""
//! ```
//!
//! [`with_position`] changes the page and the time behind it, and copies every
//! other byte, by the same rules as Folio's own codec
//! (`Library::Krds.update_positions`). It is stricter than Folio's: a file
//! with anything in it that is not understood is not changed at all.
//!
//! The underlines, notes and bookmarks are in `<stem>.azw3r`, the same container
//! with one object that nests ([`annotations`], [`with_annotations`]):
//!
//! ```text
//! annotation.cache.object { i32 how many trees,
//!   i32 kind, saved.avl.interval.tree { i32 how many,
//!     annotation.personal.<kind> { start, end, i64 made, i64 changed,
//!                                  text "0\uFFFC0", for a note its words } } }
//! ```
//!
//! `start` and `end` are strings of digits that count as a page does, and a
//! tree is in the order of `start`. A bookmark is kind 0, an underline 1, a
//! note 2. A file with anything else in that object is not changed at all.
//!
//! See the panic-freedom note in home_http.rs: the profile aborts on panic,
//! and these bytes come from another program.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::arithmetic_side_effects,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented
    )
)]

use std::ops::Range;

const MAGIC: [u8; 8] = [0, 0, 0, 0, 0, 0x1a, 0xb1, 0x26];
/// A position file is a few hundred bytes; anything larger than this is not
/// read.
pub const MAX_BYTES: usize = 1024 * 1024;
/// The levels of nested objects that are followed. Real files have two.
const MAX_DEPTH: usize = 64;

const BOOL: u8 = 0x00;
const INT32: u8 = 0x01;
const INT64: u8 = 0x02;
const STRING: u8 = 0x03;
const DOUBLE: u8 = 0x04;
const INT16: u8 = 0x05;
const FLOAT: u8 = 0x06;
const BYTE: u8 = 0x07;
const CHAR: u8 = 0x09;
const OBJECT: u8 = 0xfe;
const END: u8 = 0xff;

/// The object that says where the book opens.
const LAST_READ: &[u8] = b"lpr";
/// The object with the furthest page read.
const FURTHEST: &[u8] = b"fpr";
/// Every object that holds a page.
const POSITIONS: [&[u8]; 4] = [LAST_READ, FURTHEST, b"updated_lpr", b"sync_lpr"];

/// The object with every annotation of `<stem>.azw3r`.
const ANNOTATIONS: &[u8] = b"annotation.cache.object";
/// The annotations of one kind in it.
const TREE: &[u8] = b"saved.avl.interval.tree";

/// One value directly inside an object, as far as a page needs it.
enum Value {
    Byte(i8),
    /// Where the eight bytes of an int64 begin.
    Long(usize),
    /// Where the text of a string lies.
    Text(Range<usize>),
    Other,
}

/// A page inside the file.
struct Spot {
    last_read: bool,
    furthest: bool,
    text: Range<usize>,
    page: u64,
    /// Where the part behind `INT:INT:` begins; `None` for digits only.
    tail: Option<usize>,
    /// Where the eight bytes of the time behind the page begin.
    time: Option<usize>,
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(count)?;
        let taken = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(taken)
    }

    fn byte(&mut self) -> Option<u8> {
        self.take(1)?.first().copied()
    }

    /// A string's body: `01` for an empty one, else `00`, its length and that
    /// many bytes. An object's name is written the same way.
    fn text(&mut self) -> Option<Range<usize>> {
        match self.byte()? {
            1 => Some(self.at..self.at),
            0 => {
                let length = u16::from_be_bytes(self.take(2)?.try_into().ok()?);
                let start = self.at;
                self.take(usize::from(length))?;
                Some(start..self.at)
            }
            _ => None,
        }
    }

    fn scalar(&mut self, tag: u8) -> Option<Value> {
        let length = match tag {
            BOOL => 1,
            INT32 | FLOAT => 4,
            DOUBLE => 8,
            INT16 => 2,
            INT64 => {
                let at = self.at;
                self.take(8)?;
                return Some(Value::Long(at));
            }
            BYTE => return Some(Value::Byte(i8::from_be_bytes([self.byte()?]))),
            STRING => return self.text().map(Value::Text),
            CHAR => {
                self.text()?;
                return Some(Value::Other);
            }
            _ => return None,
        };
        self.take(length)?;
        Some(Value::Other)
    }

    /// Reads the object at the cursor to its end: its name and the first
    /// three values directly in it (a page is never behind them).
    fn object(&mut self) -> Option<(Range<usize>, Vec<Value>)> {
        if self.byte()? != OBJECT {
            return None;
        }
        let name = self.text()?;
        let mut values = Vec::new();
        let mut depth: usize = 1;
        while depth > 0 {
            let tag = self.byte()?;
            if tag == END {
                depth = depth.checked_sub(1)?;
                continue;
            }
            let value = if tag == OBJECT { Value::Other } else { self.scalar(tag)? };
            if depth == 1 && values.len() < 3 {
                values.push(value);
            }
            if tag == OBJECT {
                if depth >= MAX_DEPTH {
                    return None;
                }
                self.text()?;
                depth = depth.checked_add(1)?;
            }
        }
        Some((name, values))
    }
}

/// The number a run of digits starts with, and what is behind the digits.
fn leading_number(text: &[u8]) -> Option<(u64, &[u8])> {
    let digits = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let (number, rest) = text.split_at_checked(digits)?;
    Some((std::str::from_utf8(number).ok()?.parse().ok()?, rest))
}

/// The page in an object's position text: digits only, or `INT:INT:` and
/// something that is kept. `None` for every other form.
fn page_in(bytes: &[u8], text: &Range<usize>) -> Option<(u64, Option<usize>)> {
    let (page, rest) = leading_number(bytes.get(text.clone())?)?;
    if rest.is_empty() {
        return Some((page, None));
    }
    let (_, rest) = leading_number(rest.strip_prefix(b":")?)?;
    let tail = rest.strip_prefix(b":")?;
    Some((page, Some(text.end.checked_sub(tail.len())?)))
}

/// A cursor behind the head of the file, and how many objects follow.
fn opened(bytes: &[u8]) -> Option<(Cursor<'_>, u32)> {
    if bytes.len() > MAX_BYTES {
        return None;
    }
    let mut cursor = Cursor { bytes, at: 0 };
    if cursor.take(MAGIC.len())? != MAGIC.as_slice()
        || cursor.byte()? != INT64
        || cursor.take(8)? != 1i64.to_be_bytes().as_slice()
        || cursor.byte()? != INT32
    {
        return None;
    }
    let count = i32::from_be_bytes(cursor.take(4)?.try_into().ok()?);
    Some((cursor, u32::try_from(count).ok()?))
}

/// Every page in the file, in its order. `None` unless all of the file is
/// understood, every object that holds a page has it in a known form, and
/// exactly one says where the book opens.
fn spots(bytes: &[u8]) -> Option<Vec<Spot>> {
    let (mut cursor, count) = opened(bytes)?;
    let mut found: Vec<Spot> = Vec::new();
    for _ in 0..count {
        let (name, values) = cursor.object()?;
        let name = bytes.get(name)?;
        if !POSITIONS.contains(&name) {
            continue;
        }
        let last_read = name == LAST_READ;
        // `lpr` starts with the number of its form; the others with the page.
        let numbered = last_read && matches!(values.first(), Some(Value::Byte(form)) if *form <= 2);
        let mut values = values.into_iter().skip(usize::from(numbered));
        let Some(Value::Text(text)) = values.next() else {
            return None;
        };
        let (page, tail) = page_in(bytes, &text)?;
        let time = match values.next() {
            Some(Value::Long(at)) => Some(at),
            _ => None,
        };
        found.push(Spot { last_read, furthest: name == FURTHEST, text, page, tail, time });
    }
    let whole = cursor.at == bytes.len();
    let opens = found.iter().filter(|spot| spot.last_read).count();
    (whole && opens == 1).then_some(found)
}

/// The two pages a file remembers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pages {
    /// Where the book opens.
    pub last: u64,
    /// The furthest page read; `None` for a file that has none.
    pub furthest: Option<u64>,
}

/// The pages of a file that [`with_pages`] can change.
pub fn pages(bytes: &[u8]) -> Option<Pages> {
    let found = spots(bytes)?;
    Some(Pages {
        last: found.iter().find(|spot| spot.last_read)?.page,
        furthest: found.iter().find(|spot| spot.furthest).map(|spot| spot.page),
    })
}

/// The page the book opens on, for a file [`with_position`] can change.
pub fn position(bytes: &[u8]) -> Option<u64> {
    pages(bytes).map(|pages| pages.last)
}

/// The same file with the book on another page, read at `at` (unix seconds).
/// `None`: this file is not one that is changed.
pub fn with_position(bytes: &[u8], page: u64, at: i64) -> Option<Vec<u8>> {
    with_pages(bytes, Pages { last: page, furthest: Some(page) }, at)
}

/// [`with_position`] with a furthest page of its own; without one it is the
/// last page.
pub fn with_pages(bytes: &[u8], pages: Pages, at: i64) -> Option<Vec<u8>> {
    repaged(bytes, pages, Some(at.checked_mul(1000)?.to_be_bytes()))
}

/// The same pages in another text: the numbers change and the times stay,
/// since nobody read in between.
pub fn with_moved_pages(bytes: &[u8], pages: Pages) -> Option<Vec<u8>> {
    repaged(bytes, pages, None)
}

fn repaged(bytes: &[u8], pages: Pages, millis: Option<[u8; 8]>) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len().saturating_add(64));
    let mut done: usize = 0;
    for spot in spots(bytes)? {
        let page = pages.furthest.filter(|_| spot.furthest).unwrap_or(pages.last);
        let text = match spot.tail {
            None => page.to_string().into_bytes(),
            Some(tail) => {
                let mut text = format!("{page}:{page}:").into_bytes();
                text.extend_from_slice(bytes.get(tail..spot.text.end)?);
                text
            }
        };
        // The two bytes in front of the text are its length.
        out.extend_from_slice(bytes.get(done..spot.text.start.checked_sub(2)?)?);
        out.extend_from_slice(&u16::try_from(text.len()).ok()?.to_be_bytes());
        out.extend_from_slice(&text);
        done = spot.text.end;
        if let (Some(time), Some(millis)) = (spot.time, millis) {
            out.extend_from_slice(bytes.get(done..time)?);
            out.extend_from_slice(&millis);
            done = time.checked_add(millis.len())?;
        }
    }
    out.extend_from_slice(bytes.get(done..)?);
    Some(out)
}

/// What an annotation is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Bookmark,
    Underline,
    Note,
}

/// One annotation: the bytes of the book's text it is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Annotation {
    pub kind: Kind,
    pub start: u64,
    pub end: u64,
    /// When it was made (unix milliseconds); 0 when the file does not say.
    pub made: i64,
}

/// An annotation and where it lies in the file.
struct Entry {
    what: Annotation,
    whole: Range<usize>,
    start: Range<usize>,
    end: Range<usize>,
}

/// The annotations of one kind. `counted`: from the tag of the kind to where
/// the number of entries begins.
struct Tree {
    counted: Range<usize>,
    entries: Vec<Entry>,
}

/// [`ANNOTATIONS`]: where the number of trees begins, the trees, and where the
/// last one ends.
struct Forest {
    count: usize,
    trees: Vec<Tree>,
    end: usize,
}

impl Cursor<'_> {
    fn int(&mut self) -> Option<i32> {
        (self.byte()? == INT32).then_some(())?;
        Some(i32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }

    fn named(&mut self) -> Option<&[u8]> {
        (self.byte()? == OBJECT).then_some(())?;
        let name = self.text()?;
        self.bytes.get(name)
    }

    /// A string of digits, written as this module writes one.
    fn offset(&mut self) -> Option<(u64, Range<usize>)> {
        (self.byte()? == STRING).then_some(())?;
        let text = self.text()?;
        let digits = std::str::from_utf8(self.bytes.get(text.clone())?).ok()?;
        let offset: u64 = digits.parse().ok()?;
        (offset.to_string() == digits).then_some((offset, text))
    }

    fn entry(&mut self, kind: Kind) -> Option<Entry> {
        let begin = self.at;
        let name: &[u8] = match kind {
            Kind::Bookmark => b"annotation.personal.bookmark",
            Kind::Underline => b"annotation.personal.highlight",
            Kind::Note => b"annotation.personal.note",
        };
        (self.named()? == name).then_some(())?;
        let (start, start_at) = self.offset()?;
        let (end, end_at) = self.offset()?;
        let mut made = None;
        loop {
            let value = match self.byte()? {
                END => break,
                tag => self.scalar(tag)?,
            };
            if let (None, Value::Long(at)) = (made, value) {
                let time = self.bytes.get(at..at.checked_add(8)?)?;
                made = Some(i64::from_be_bytes(time.try_into().ok()?));
            }
        }
        (start <= end).then_some(Entry {
            what: Annotation { kind, start, end, made: made.unwrap_or(0) },
            whole: begin..self.at,
            start: start_at,
            end: end_at,
        })
    }

    fn forest(&mut self) -> Option<Forest> {
        let count = self.at;
        let mut trees = Vec::new();
        for _ in 0..u32::try_from(self.int()?).ok()? {
            let begin = self.at;
            let kind = match self.int()? {
                0 => Kind::Bookmark,
                1 => Kind::Underline,
                2 => Kind::Note,
                _ => return None,
            };
            (self.named()? == TREE).then_some(())?;
            let counted = begin..self.at;
            let mut entries = Vec::new();
            for _ in 0..u32::try_from(self.int()?).ok()? {
                entries.push(self.entry(kind)?);
            }
            (self.byte()? == END).then_some(())?;
            trees.push(Tree { counted, entries });
        }
        let end = self.at;
        (self.byte()? == END).then_some(Forest { count, trees, end })
    }
}

/// The annotations of a file, `Some(None)` for one that has no object for
/// them, and `None` unless all of the file is understood.
fn forest(bytes: &[u8]) -> Option<Option<Forest>> {
    let (mut cursor, count) = opened(bytes)?;
    let mut found = None;
    for _ in 0..count {
        let begin = cursor.at;
        let (name, _) = cursor.object()?;
        if bytes.get(name)? != ANNOTATIONS {
            continue;
        }
        let mut inside = Cursor { bytes, at: begin };
        inside.named()?;
        let forest = inside.forest()?;
        if inside.at != cursor.at || found.replace(forest).is_some() {
            return None;
        }
    }
    (cursor.at == bytes.len()).then_some(found)
}

/// Every annotation of a `<stem>.azw3r`, in the order of the file. `None` for
/// a file that [`with_annotations`] would not change.
pub fn annotations(bytes: &[u8]) -> Option<Vec<Annotation>> {
    let trees = forest(bytes)?.map(|forest| forest.trees).unwrap_or_default();
    Some(trees.iter().flat_map(|tree| &tree.entries).map(|entry| entry.what).collect())
}

/// The same file with each annotation at another place, `places` being one
/// for each of [`annotations`]; one without a place goes. The order by start
/// is kept where the file had it, and a kind that has none left goes too, as
/// the Kindle has no empty tree. Every other byte is copied.
pub fn with_annotations(bytes: &[u8], places: &[Option<(u64, u64)>]) -> Option<Vec<u8>> {
    let Some(forest) = forest(bytes)? else {
        return places.is_empty().then(|| bytes.to_vec());
    };
    let mut places = places.iter();
    let number = |out: &mut Vec<u8>, count: usize| -> Option<()> {
        out.push(INT32);
        out.extend_from_slice(&i32::try_from(count).ok()?.to_be_bytes());
        Some(())
    };
    let mut trees = Vec::new();
    for tree in &forest.trees {
        let sorted = tree.entries.is_sorted_by_key(|entry| entry.what.start);
        let mut kept = Vec::new();
        for entry in &tree.entries {
            if let Some((start, end)) = places.next()? {
                kept.push((*start, *end, entry));
            }
        }
        if sorted {
            kept.sort_by_key(|(start, _, _)| *start);
        }
        if !kept.is_empty() || tree.entries.is_empty() {
            trees.push((tree, kept));
        }
    }
    if places.next().is_some() {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len().saturating_add(64));
    out.extend_from_slice(bytes.get(..forest.count)?);
    number(&mut out, trees.len())?;
    for (tree, kept) in trees {
        out.extend_from_slice(bytes.get(tree.counted.clone())?);
        number(&mut out, kept.len())?;
        for (start, end, entry) in kept {
            let mut done = entry.whole.start;
            for (value, text) in [(start, &entry.start), (end, &entry.end)] {
                let value = value.to_string();
                // The two bytes in front of the text are its length.
                out.extend_from_slice(bytes.get(done..text.start.checked_sub(2)?)?);
                out.extend_from_slice(&u16::try_from(value.len()).ok()?.to_be_bytes());
                out.extend_from_slice(value.as_bytes());
                done = text.end;
            }
            out.extend_from_slice(bytes.get(done..entry.whole.end)?);
        }
        out.push(END);
    }
    out.extend_from_slice(bytes.get(forest.end..)?);
    Some(out)
}

/// A position file for a book its reader has not opened on this Kindle: what
/// the reader application itself writes when it opens a book for the first
/// time. That has no furthest page yet. `at` in unix seconds.
pub fn first(page: u64, at: i64) -> Vec<u8> {
    let digits = page.to_string();
    let text = |out: &mut Vec<u8>, text: &str| {
        out.push(0);
        // A name or the digits of a u64: never near the limit of the length.
        out.extend_from_slice(&u16::try_from(text.len()).unwrap_or(0).to_be_bytes());
        out.extend_from_slice(text.as_bytes());
    };
    let long = |out: &mut Vec<u8>, value: i64| {
        out.push(INT64);
        out.extend_from_slice(&value.to_be_bytes());
    };
    let mut out = MAGIC.to_vec();
    long(&mut out, 1);
    out.push(INT32);
    out.extend_from_slice(&2i32.to_be_bytes());

    out.push(OBJECT);
    text(&mut out, "whisperstore.migration.status");
    out.extend_from_slice(&[BOOL, 0, BOOL, 0, END]);

    out.push(OBJECT);
    text(&mut out, "lpr");
    out.extend_from_slice(&[BYTE, 2, STRING]);
    text(&mut out, &digits);
    long(&mut out, at.saturating_mul(1000));
    out.push(END);
    out
}

/// Position files of the shape the Paperwhite 12 writes, for the tests here
/// and elsewhere.
#[cfg(test)]
pub(crate) mod samples {
    use super::*;

    pub fn text(value: &str) -> Vec<u8> {
        let mut out = vec![STRING, 0];
        out.extend_from_slice(&(value.len() as u16).to_be_bytes());
        out.extend_from_slice(value.as_bytes());
        out
    }

    pub fn long(value: i64) -> Vec<u8> {
        [&[INT64][..], &value.to_be_bytes()].concat()
    }

    pub fn object(name: &str, values: &[Vec<u8>]) -> Vec<u8> {
        let mut out = vec![OBJECT, 0];
        out.extend_from_slice(&(name.len() as u16).to_be_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend(values.concat());
        out.push(END);
        out
    }

    pub fn blob(objects: &[Vec<u8>]) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend(long(1));
        out.push(INT32);
        out.extend_from_slice(&(objects.len() as i32).to_be_bytes());
        out.extend(objects.concat());
        out
    }

    /// The six objects of a real file, in its order, with these two texts.
    pub fn with_texts(furthest: &str, last: &str, millis: i64) -> Vec<u8> {
        let int = |value: i32| [&[INT32][..], &value.to_be_bytes()].concat();
        let double = |value: f64| [&[DOUBLE][..], &value.to_be_bytes()].concat();
        blob(&[
            object(
                "timer.model",
                &[
                    long(0),
                    long(0),
                    long(0),
                    double(0.5),
                    object("timer.average.calculator", &[int(1), int(1), int(0), int(0)]),
                ],
            ),
            object("fpr", &[text(furthest), long(-1), long(-1), vec![STRING, 1], vec![STRING, 1]]),
            object("book.info.store", &[long(107), double(1.25)]),
            object("page.history.store", &[int(0)]),
            object("whisperstore.migration.status", &[vec![BOOL, 0], vec![BOOL, 0]]),
            object("lpr", &[vec![BYTE, 2], text(last), long(millis)]),
        ])
    }

    /// An annotation: its start, its end, when it was made and, for a note,
    /// its words.
    pub type Mark<'a> = (u64, u64, i64, &'a str);

    /// An annotation file: every tree as its kind and its entries.
    pub fn annotated(trees: &[(i32, &[Mark])]) -> Vec<u8> {
        let int = |value: i32| [&[INT32][..], &value.to_be_bytes()].concat();
        let mut values = vec![int(trees.len() as i32)];
        for (kind, entries) in trees {
            let name = ["bookmark", "highlight", "note"][*kind as usize];
            let mut tree = vec![int(entries.len() as i32)];
            for (start, end, made, words) in *entries {
                let mut entry = vec![text(&start.to_string()), text(&end.to_string())];
                entry.extend([long(*made), long(*made), text("0\u{fffc}0")]);
                if *kind == 2 {
                    entry.push(text(words));
                }
                tree.push(object(&format!("annotation.personal.{name}"), &entry));
            }
            values.extend([int(*kind), object("saved.avl.interval.tree", &tree)]);
        }
        blob(&[
            object("next.in.series.info.data", &[vec![STRING, 1]]),
            object("annotation.cache.object", &values),
            object("ReaderMetrics", &[int(1), text("booklaunchedbefore"), text("true")]),
        ])
    }

    /// A book left on `page` at `at` (unix seconds).
    pub fn left_on(page: u64, at: i64) -> Vec<u8> {
        with_texts(&page.to_string(), &page.to_string(), at * 1000)
    }
}

#[cfg(test)]
mod tests {
    use super::samples::*;
    use super::*;

    const AT: i64 = 1_798_000_000;

    fn hex(bytes: &[u8]) -> String {
        crate::api::hex(bytes)
    }

    #[test]
    fn a_file_the_kindle_wrote_says_on_which_page_the_book_opens() {
        assert_eq!(position(&with_texts("31740", "12036", 1_797_700_000_000)), Some(12_036));
        assert_eq!(position(&left_on(0, AT)), Some(0));
    }

    #[test]
    fn changing_the_page_leaves_every_other_byte_of_the_file_as_it_was() {
        let before = with_texts("31740", "12036", 1_797_700_000_000);
        // More digits than before, so everything behind them moves.
        let after = with_position(&before, 108_250, AT).unwrap();
        assert_eq!(position(&after), Some(108_250));
        // Written out: the same six objects, the two pages and their times.
        let expected = {
            let mut objects = before.clone();
            for (old, new) in [
                (
                    [text("31740"), long(-1), long(-1)].concat(),
                    [text("108250"), long(AT * 1000), long(-1)].concat(),
                ),
                (
                    [text("12036"), long(1_797_700_000_000)].concat(),
                    [text("108250"), long(AT * 1000)].concat(),
                ),
            ] {
                let at = objects.windows(old.len()).position(|window| window == old).unwrap();
                drop(objects.splice(at..at + old.len(), new));
            }
            objects
        };
        assert_eq!(hex(&after), hex(&expected));
        // The way back is the file as it was, but for the times.
        let back = with_position(&after, 12_036, 1_797_700_000).unwrap();
        assert_eq!(position(&back), Some(12_036));
        assert_eq!(back.len(), before.len());
    }

    /// `[before, after]` as Folio's own codec has them (`Library::Krds
    /// .update_positions(before, 108250, at: Time.at(1798000000))`).
    const FOLIO: [(&str, &str, &str); 2] = [
        (
            "31740",
            "31739",
            "00000000001ab1260200000000000000010100000006fe00000b74696d65722e6d6f64656c020000000000000000020000000000000000020000000000000000043fe0000000000000fe00001874696d65722e617665726167652e63616c63756c61746f720100000001010000000101000000000100000000fffffe0000036670720300000631303832353002000001a2a126bc0002ffffffffffffffff03010301fffe00000f626f6f6b2e696e666f2e73746f726502000000000000006b043ff4000000000000fffe000012706167652e686973746f72792e73746f72650100000000fffe00001d7768697370657273746f72652e6d6967726174696f6e2e73746174757300000000fffe0000036c707207020300000631303832353002000001a2a126bc00ff",
        ),
        (
            "31740",
            "31739:31739:15:REFU\n==",
            "00000000001ab1260200000000000000010100000006fe00000b74696d65722e6d6f64656c020000000000000000020000000000000000020000000000000000043fe0000000000000fe00001874696d65722e617665726167652e63616c63756c61746f720100000001010000000101000000000100000000fffffe0000036670720300000631303832353002000001a2a126bc0002ffffffffffffffff03010301fffe00000f626f6f6b2e696e666f2e73746f726502000000000000006b043ff4000000000000fffe000012706167652e686973746f72792e73746f72650100000000fffe00001d7768697370657273746f72652e6d6967726174696f6e2e73746174757300000000fffe0000036c70720702030000183130383235303a3130383235303a31353a524546550a3d3d02000001a2a126bc00ff",
        ),
    ];

    #[test]
    fn the_same_edit_as_folios_gives_the_same_bytes() {
        for (furthest, last, after) in FOLIO {
            let before = with_texts(furthest, last, 1_797_700_000_000);
            assert_eq!(position(&before), Some(31_739), "{last}");
            assert_eq!(hex(&with_position(&before, 108_250, AT).unwrap()), after, "{last}");
        }
    }

    #[test]
    fn a_position_in_a_form_nobody_knows_is_left_alone() {
        for unknown in ["", "abc", "12x", "12:", "12:13", "12:x:rest", ":12", "-5", "99999999999999999999999"] {
            for file in [with_texts("31740", unknown, 0), with_texts(unknown, "31740", 0)] {
                assert_eq!(position(&file), None, "{unknown:?}");
                assert_eq!(with_position(&file, 1, AT), None, "{unknown:?}");
            }
        }
        // No last page, two of them, one that is no text, and a page in an
        // object that has it nowhere.
        let lpr = object("lpr", &[vec![BYTE, 2], text("5"), long(0)]);
        let fpr = object("fpr", &[text("5"), long(-1)]);
        for objects in [
            vec![fpr.clone()],
            vec![lpr.clone(), fpr.clone(), lpr.clone()],
            vec![fpr.clone(), object("lpr", &[vec![BYTE, 2], long(5)])],
            vec![fpr.clone(), object("lpr", &[vec![BYTE, 3], text("5")])],
            vec![lpr.clone(), object("sync_lpr", &[vec![BOOL, 0]])],
        ] {
            assert_eq!(with_position(&blob(&objects), 1, AT), None);
        }
    }

    #[test]
    fn a_damaged_file_is_never_changed_and_never_ends_the_daemon() {
        let whole = left_on(31_740, AT);
        for cut in 0..whole.len() {
            assert_eq!(with_position(&whole[..cut], 1, AT), None, "cut at {cut}");
        }
        for at in 0..whole.len() {
            let mut bent = whole.clone();
            bent[at] ^= 0x55;
            let _ = with_position(&bent, 1, AT);
        }
        let mut longer = whole.clone();
        longer.push(0);
        assert_eq!(position(&longer), None, "something behind the last object");
        assert_eq!(position(&vec![0; MAX_BYTES + 1]), None);

        // Objects in objects, up to the limit and beyond it.
        let nested = |levels: usize| {
            let mut inner = object("deep", &[]);
            for _ in 1..levels {
                inner = object("deep", &[inner]);
            }
            blob(&[inner, object("lpr", &[vec![BYTE, 2], text("5"), long(0)])])
        };
        assert_eq!(position(&nested(64)), Some(5));
        assert_eq!(position(&nested(65)), None);
    }

    #[test]
    fn a_new_file_is_the_one_the_kindle_writes_when_a_book_is_opened_for_the_first_time() {
        // The bytes of a Paperwhite 12, up to the milliseconds of its clock.
        const OPENED: &str = concat!(
            "00000000001ab126", "020000000000000001", "0100000002",
            "fe00001d", "7768697370657273746f72652e6d6967726174696f6e2e737461747573", "00000000ff",
            "fe0000036c7072", "0702", "03000004", "31383734", "02000001a2a5828072ff",
        );
        let new = first(1874, 1_798_073_122);
        assert_eq!(hex(&new).replace("000001a2a5827cd0", "000001a2a5828072"), OPENED);
        assert_eq!(pages(&new), Some(Pages { last: 1874, furthest: None }));
        // It is a file like any other from then on.
        assert_eq!(with_position(&new, 36_750, AT), Some(first(36_750, AT)));
    }
    /// Files a Paperwhite 12 wrote, with the annotations a hex dump shows.
    const PAPERWHITE: [(&[u8], [Annotation; 3]); 3] = {
        const fn all(numbers: [u64; 6], made: [i64; 3]) -> [Annotation; 3] {
            let [a, b, c, d, e, f] = numbers;
            let [first, second, note] = made;
            [
                Annotation { kind: Kind::Underline, start: a, end: b, made: first },
                Annotation { kind: Kind::Underline, start: c, end: d, made: second },
                Annotation { kind: Kind::Note, start: e, end: f, made: note },
            ]
        }
        [
            (
                include_bytes!("../fixtures/sidecars/pw12_camus_reader1.azw3r"),
                all(
                    [1165, 1819, 2061, 2409, 2398, 2409],
                    [0x01a2_9ddc_6d17, 0x01a2_9ddc_7bf0, 0x01a2_9ddc_8d47],
                ),
            ),
            (
                include_bytes!("../fixtures/sidecars/pw12_camus_reader2.azw3r"),
                all(
                    [6363, 6944, 7139, 7635, 7622, 7635],
                    [0x01a2_9ddb_b192, 0x01a2_9ddb_be77, 0x01a2_9ddb_d4c7],
                ),
            ),
            (
                include_bytes!("../fixtures/sidecars/pw12_pirandello.azw3r"),
                all(
                    [8251, 8551, 8990, 9168, 9167, 9168],
                    [0x01a2_9397_701f, 0x01a2_9397_8a59, 0x01a2_9397_bfdb],
                ),
            ),
        ]
    };

    fn stay(found: &[Annotation]) -> Vec<Option<(u64, u64)>> {
        found.iter().map(|one| Some((one.start, one.end))).collect()
    }

    #[test]
    fn annotations_that_stay_where_they_are_give_the_very_file_the_kindle_wrote() {
        for (file, expected) in PAPERWHITE {
            assert_eq!(annotations(file).unwrap(), expected);
            assert_eq!(hex(&with_annotations(file, &stay(&expected)).unwrap()), hex(file));
        }
        // One that is not in the order of start is not put in order either.
        let odd = annotated(&[(1, &[(900, 950, 1, ""), (100, 150, 2, "")])]);
        assert_eq!(with_annotations(&odd, &[Some((900, 950)), Some((100, 150))]).unwrap(), odd);
        // The rest of the file is there, and nothing to move.
        let none = with_texts("5", "5", 0);
        assert_eq!(annotations(&none), Some(Vec::new()));
        assert_eq!(with_annotations(&none, &[]).unwrap(), none);
    }

    #[test]
    fn moved_annotations_keep_their_words_and_dates_and_the_order_of_the_file() {
        let file = annotated(&[
            (0, &[(5, 5, 11, "")]),
            (1, &[(100, 150, 21, ""), (400, 460, 22, ""), (900, 950, 23, "")]),
            (2, &[(455, 460, 31, "Why?"), (940, 950, 32, "Egon said so")]),
        ]);
        // The chapter of the first underline is behind the others now, the
        // second underline is gone, and one number has more digits.
        let places = [
            Some((7, 7)),
            Some((12_000, 12_050)),
            None,
            Some((90, 140)),
            Some((300, 301)),
            Some((130, 140)),
        ];
        let expected = annotated(&[
            (0, &[(7, 7, 11, "")]),
            (1, &[(90, 140, 23, ""), (12_000, 12_050, 21, "")]),
            (2, &[(130, 140, 32, "Egon said so"), (300, 301, 31, "Why?")]),
        ]);
        assert_eq!(hex(&with_annotations(&file, &places).unwrap()), hex(&expected));
        // No underline left: no tree of underlines.
        let places = [Some((5, 5)), None, None, None, Some((455, 460)), Some((940, 950))];
        let expected = annotated(&[
            (0, &[(5, 5, 11, "")]),
            (2, &[(455, 460, 31, "Why?"), (940, 950, 32, "Egon said so")]),
        ]);
        assert_eq!(hex(&with_annotations(&file, &places).unwrap()), hex(&expected));
        assert_eq!(with_annotations(&file, &places[1..]), None, "one place for each");
    }

    #[test]
    fn an_annotation_file_that_is_damaged_or_holds_a_kind_nobody_knows_is_left_alone() {
        let (file, found) = PAPERWHITE[0];
        for cut in 0..file.len() {
            assert_eq!(annotations(&file[..cut]), None, "cut at {cut}");
        }
        for at in 0..file.len() {
            for bits in [0x55, 0x01, 0x80] {
                let mut bent = file.to_vec();
                bent[at] ^= bits;
                let _ = with_annotations(&bent, &stay(&found));
            }
        }
        let good = annotated(&[(1, &[(100, 150, 21, "")])]);
        for (old, new) in [
            // Another kind, another name, a number in another form, an end
            // before its start.
            (&[INT32, 0, 0, 0, 1, OBJECT][..], &[INT32, 0, 0, 0, 10, OBJECT][..]),
            (b"personal.highlight", b"personal.hi-lights"),
            (b"\0\x03100", b"\0\x030x9"),
            (b"\0\x03100", b"\0\x03010"),
            (b"\0\x03150", b"\0\x03015"),
            (b"\0\x03150", b"\0\x03020"),
            (b"\0\x03150", b"\0\x03 99"),
            (b"\0\x03150", b"\0\x0299"),
        ] {
            let mut bent = good.clone();
            let at = bent.windows(old.len()).position(|window| window == old).unwrap();
            drop(bent.splice(at..at + old.len(), new.iter().copied()));
            assert_eq!(annotations(&bent), None, "{new:?}");
        }
    }

    #[test]
    fn a_page_in_another_version_of_the_book_keeps_the_time_it_was_read() {
        let before = with_texts("31740", "12036", 1_797_700_000_000);
        let moved = with_moved_pages(&before, Pages { last: 108_250, furthest: Some(131_740) });
        assert_eq!(hex(&moved.unwrap()), hex(&with_texts("131740", "108250", 1_797_700_000_000)));
    }
}
