//! The books that were sent from the catalog without a network
//! (`OFFLINE=1`): one small file, `<base>/outbox.json`, so that they are still
//! sent after a restart of the Kindle. The catalog's worker (catalog.rs) sends
//! them in order, through the call every other book is sent with.
//!
//! A book leaves the list only with an answer of Folio's that will not
//! change. When that answer was no, the book stays in the file under
//! `refused` until the person has been told.
//!
//! See the panic-freedom note in home_http.rs.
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

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::api::valid_reader_id;
use crate::catalog_api::{clean, valid_book_id};
use crate::config::Config;
use crate::state;

/// The most books that wait, and the most refusals that are remembered.
pub const MAX_BOOKS: usize = 20;
/// Longest title kept, in characters.
const MAX_TITLE: usize = 300;
/// The file is never read past this size: twenty of each are a few KB.
const MAX_BYTES: u64 = 64 * 1024;

pub fn path(config: &Config) -> PathBuf {
    config.base_dir.join("outbox.json")
}

/// A book somebody wants on this Kindle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wanted {
    pub id: String,
    pub title: String,
    /// The reader who sent it; empty without reader profiles.
    #[serde(default)]
    pub u: String,
}

/// One that Folio would not send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refused {
    #[serde(flatten)]
    pub book: Wanted,
    /// The code of the catalog's notice that says why; empty when the book's
    /// own page does.
    #[serde(default)]
    pub why: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outbox {
    /// In the order they were asked for.
    #[serde(default)]
    pub books: Vec<Wanted>,
    #[serde(default)]
    pub refused: Vec<Refused>,
}

impl Outbox {
    /// What the file holds. The file lies on the userstore, so everything in
    /// it is checked again; one that cannot be read is an empty list.
    pub fn load(path: &Path) -> Outbox {
        let read = || -> Option<Outbox> {
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
                .ok()?;
            if !file.metadata().ok()?.is_file() {
                return None;
            }
            let mut bytes = Vec::new();
            file.take(MAX_BYTES).read_to_end(&mut bytes).ok()?;
            serde_json::from_slice(&bytes).ok()
        };
        let mut found = read().unwrap_or_default();
        let mut known = HashSet::new();
        let mut fits = |book: &mut Wanted| {
            book.title = clean(&book.title, MAX_TITLE);
            valid_book_id(&book.id)
                && (book.u.is_empty() || valid_reader_id(&book.u))
                && known.insert(book.id.clone())
        };
        found.books.retain_mut(&mut fits);
        found.refused.retain_mut(|refused| fits(&mut refused.book));
        found.books.truncate(MAX_BOOKS);
        found.refused.truncate(MAX_BOOKS);
        found
    }

    /// Writes the file atomically, or removes it when there is nothing in it.
    /// Never creates a directory: a missing base directory is an error.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if *self == Outbox::default() {
            return match fs::remove_file(path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        let tmp = path.with_extension("json.tmp");
        let mut file = state::create_nofollow(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    }

    pub fn holds(&self, id: &str) -> bool {
        self.books.iter().any(|book| book.id == id)
    }

    /// Adds a book at the end; one that waits already keeps its place. False:
    /// the list is full.
    pub fn add(&mut self, book: Wanted) -> bool {
        self.refused.retain(|refused| refused.book.id != book.id);
        if self.holds(&book.id) {
            return true;
        }
        if self.books.len() >= MAX_BOOKS {
            return false;
        }
        self.books.push(Wanted {
            title: clean(&book.title, MAX_TITLE),
            ..book
        });
        true
    }

    /// Folio has answered about this book. `why`: it said no.
    pub fn answered(&mut self, id: &str, why: Option<&str>) {
        let Some(at) = self.books.iter().position(|book| book.id == id) else {
            return;
        };
        let book = self.books.remove(at);
        if let Some(why) = why {
            self.refused.push(Refused {
                book,
                why: why.to_string(),
            });
            if self.refused.len() > MAX_BOOKS {
                self.refused.remove(0);
            }
        }
    }

    /// The person has been told. True: there was something to tell.
    pub fn told(&mut self, id: &str) -> bool {
        let before = self.refused.len();
        self.refused.retain(|refused| refused.book.id != id);
        self.refused.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kindled-outbox-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("outbox.json")
    }

    fn wanted(n: usize) -> Wanted {
        Wanted {
            id: format!("{n:020x}"),
            title: format!("Book {n}"),
            u: "2".into(),
        }
    }

    #[test]
    fn the_books_and_the_refusals_are_there_again_after_a_restart_in_their_order() {
        let path = file("restart");
        let mut outbox = Outbox::default();
        for n in [3, 1, 2] {
            assert!(outbox.add(wanted(n)));
        }
        outbox.answered(&wanted(1).id, Some("unknown"));
        outbox.save(&path).unwrap();
        let again = Outbox::load(&path);
        assert_eq!(again, outbox);
        assert_eq!(again.books, [wanted(3), wanted(2)]);
        assert_eq!(again.refused[0].book, wanted(1));

        // Sent and told: nothing is left, not even the file.
        let mut outbox = again;
        outbox.answered(&wanted(3).id, None);
        outbox.answered(&wanted(2).id, None);
        assert!(outbox.told(&wanted(1).id));
        assert!(!outbox.told(&wanted(1).id));
        outbox.save(&path).unwrap();
        assert!(!path.exists());
        outbox.save(&path).unwrap();
        assert_eq!(Outbox::load(&path), Outbox::default());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn twenty_books_wait_at_most_and_each_only_once() {
        let mut outbox = Outbox::default();
        for n in 0..MAX_BOOKS {
            assert!(outbox.add(wanted(n)));
        }
        assert!(!outbox.add(wanted(99)));
        assert!(outbox.add(wanted(4)), "it waits already");
        assert_eq!(outbox.books.len(), MAX_BOOKS);
        assert_eq!(outbox.books[4], wanted(4));
        // Asked for again after a no: it waits again, and the no is forgotten.
        outbox.answered(&wanted(4).id, Some("refused"));
        assert!(outbox.add(wanted(4)));
        assert!(outbox.refused.is_empty() && outbox.holds(&wanted(4).id));
    }

    #[test]
    fn a_damaged_or_foreign_file_holds_no_book_that_could_not_have_been_sent() {
        let path = file("damaged");
        for text in ["", "{", "[]", "null", "{\"books\": 3}"] {
            fs::write(&path, text).unwrap();
            assert_eq!(Outbox::load(&path), Outbox::default(), "{text}");
        }
        let good = wanted(7);
        fs::write(
            &path,
            serde_json::json!({ "books": [
                { "id": "../../etc", "title": "No id" },
                { "id": good.id, "title": "Book 7", "u": "2" },
                { "id": good.id, "title": "Twice" },
                { "id": wanted(8).id, "title": "No reader", "u": "x&y=1" },
            ] })
            .to_string(),
        )
        .unwrap();
        assert_eq!(Outbox::load(&path).books, [good]);
        // A link in its place is neither read nor written through.
        let elsewhere = path.with_file_name("elsewhere.json");
        fs::rename(&path, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert_eq!(Outbox::load(&path), Outbox::default());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
