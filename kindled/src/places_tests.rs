// A book gets a new version while its readers have places in the old one
// (`KEEP_PLACES=1`), against an HTTP stand-in for Folio. This is the inside of
// `sync::tests::places`.

use std::panic::{catch_unwind, AssertUnwindSafe};

use super::*;
use crate::krds::samples::{annotated, with_texts, Mark};
use crate::sync::places::cut;

/// The three versions of the book, as its files on the way to the Kindle.
const FIRST: &[u8] = b"the first version";
const SECOND: &[u8] = b"the second version, longer";
const THIRD: &[u8] = b"the third one";

/// When the live sidecar and the one put aside were last written.
const LIVE: u64 = 1_790_000_000;
const ASIDE: u64 = 1_790_000_500;
/// When the places in them were made (milliseconds): never changed.
const MADE: i64 = 1_789_000_000_000;

/// A passage of the first version that is in no later one.
const CUT_OUT: std::ops::Range<u64> = 7_000..8_000;

/// How far the text behind a place moved from one version to another. `None`:
/// Folio does not know one of them.
fn shift(from: &str, to: &str) -> Option<u64> {
    let [first, second, third] = [FIRST, SECOND, THIRD].map(sha256_hex);
    match (from, to) {
        (old, new) if old == first && new == second => Some(100),
        (old, new) if old == second && new == third => Some(5_000),
        (old, new) if old == first && new == third => Some(5_100),
        _ => None,
    }
}

/// What Folio answers.
fn answer(question: &serde_json::Value) -> (u16, Vec<u8>) {
    let (from, to) = (question["from"].as_str().unwrap(), question["to"].as_str().unwrap());
    let Some(shift) = shift(from, to) else {
        return (404, br#"{"error":"unknown version"}"#.to_vec());
    };
    let first = from == sha256_hex(FIRST);
    let gone = |at: u64| first && CUT_OUT.contains(&at);
    let (offsets, ranges) = (question["offsets"].as_array().unwrap(), question["ranges"].as_array().unwrap());
    assert!(offsets.len() <= 2000 && ranges.len() <= 2000, "more than Folio takes");
    let offsets: Vec<_> = offsets
        .iter()
        .map(|at| at.as_u64().unwrap())
        .map(|at| match gone(at) {
            true => serde_json::json!({ "at": CUT_OUT.start + shift, "how": "near" }),
            false => serde_json::json!({ "at": at + shift, "how": "same" }),
        })
        .collect();
    let ranges: Vec<_> = ranges
        .iter()
        .map(|range| (range[0].as_u64().unwrap(), range[1].as_u64().unwrap()))
        .map(|(start, end)| (!gone(start)).then_some([start + shift, end + shift]))
        .collect();
    json(serde_json::json!({ "offsets": offsets, "ranges": ranges }))
}

type Say = Box<dyn Fn(&serde_json::Value) -> (u16, Vec<u8>) + Send>;
type Do = Box<dyn FnOnce() + Send>;

/// Folio, with the version it has now and what it says about places.
struct Folio {
    server: TestServer,
    version: Arc<Mutex<&'static [u8]>>,
    say: Arc<Mutex<Say>>,
    /// How it answers an upload.
    takes: Arc<AtomicU16>,
    /// The reader whose uploads it refuses, and with which status.
    refuses: Arc<Mutex<Option<(&'static str, u16)>>>,
    /// What happens on the Kindle while the next file comes down.
    meanwhile: Arc<Mutex<Option<Do>>>,
}

impl Folio {
    fn new() -> Folio {
        let version = Arc::new(Mutex::new(SECOND));
        let say: Arc<Mutex<Say>> = Arc::new(Mutex::new(Box::new(answer)));
        let takes = ok_puts();
        let refuses: Arc<Mutex<Option<(&'static str, u16)>>> = Arc::default();
        let refused = Arc::clone(&refuses);
        let meanwhile: Arc<Mutex<Option<Do>>> = Arc::default();
        let (now, says) = (Arc::clone(&version), Arc::clone(&say));
        let (put, happens) = (Arc::clone(&takes), Arc::clone(&meanwhile));
        let server = TestServer::start(move |request| {
            let bytes = *now.lock().unwrap();
            match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/api/v1/manifest") => json(manifest(bytes)),
                ("GET", "/api/v1/books/a/file") => {
                    if let Some(happens) = happens.lock().unwrap().take() {
                        happens();
                    }
                    (200, bytes.to_vec())
                }
                ("POST", "/api/v1/books/a/places") => {
                    (says.lock().unwrap())(&serde_json::from_slice(&request.body).unwrap())
                }
                ("PUT", p) if p.contains("reading_state") => {
                    match *refused.lock().unwrap() {
                        Some((reader, status)) if request.reader.as_deref() == Some(reader) => {
                            (status, br#"{"error":"unknown reader"}"#.to_vec())
                        }
                        _ => put_reply(put.load(Ordering::SeqCst), request),
                    }
                }
                _ => (200, br#"{"ok":true}"#.to_vec()),
            }
        });
        Folio { server, version, say, takes, refuses, meanwhile }
    }

    fn has(&self, version: &'static [u8]) {
        *self.version.lock().unwrap() = version;
    }

    fn says(&self, say: impl Fn(&serde_json::Value) -> (u16, Vec<u8>) + Send + 'static) {
        *self.say.lock().unwrap() = Box::new(say);
    }

    fn asked(&self) -> usize {
        self.server.count("POST", "/api/v1/books/a/places")
    }

    /// The uploads so far: whose, and which file its places count in.
    fn sent(&self) -> Vec<(Option<String>, Option<String>)> {
        let requests = self.server.requests.lock().unwrap();
        let puts = requests.iter().filter(|request| request.method == "PUT");
        puts.map(|request| (request.reader.clone(), request.text.clone())).collect()
    }
}

fn manifest(version: &[u8]) -> serde_json::Value {
    let mut manifest = one_book_manifest();
    manifest["items"][0]["size"] = serde_json::json!(version.len());
    manifest["items"][0]["sha256"] = serde_json::json!(sha256_hex(version));
    manifest
}

/// The page file of a book left on `last`, and the furthest page.
fn page(furthest: u64, last: u64) -> Vec<u8> {
    with_texts(&furthest.to_string(), &last.to_string(), MADE)
}

fn page_file(shift: u64) -> Vec<u8> {
    page(31_740 + shift, 12_036 + shift)
}

/// Serena's underlines and notes: one passage with a note on it, one that is
/// cut out with a note of its own, one more; and a bookmark.
fn notes_file(shift: u64) -> Vec<u8> {
    notes_with(shift, None)
}

/// The same with one more underline, before all others: where it is, and when
/// it was made.
fn notes_with(shift: u64, more: Option<(u64, u64, i64)>) -> Vec<u8> {
    let marks = |marks: &[Mark<'static>]| -> Vec<Mark<'static>> {
        let there = |mark: &&Mark| shift == 0 || mark.3 != "cut out";
        marks
            .iter()
            .filter(there)
            .map(|&(start, end, made, words)| match words {
                // Its passage is gone: the nearest place.
                "Is it so?" if shift > 0 => {
                    (CUT_OUT.start + shift, CUT_OUT.start + shift + 1, made, words)
                }
                _ => (start + shift, end + shift, made, words),
            })
            .collect()
    };
    let mut lines: Vec<Mark> =
        more.map(|(start, end, made)| (start, end, made, "")).into_iter().collect();
    lines.extend(marks(&[
        (1_165, 1_819, MADE + 1, ""),
        (7_100, 7_300, MADE + 2, "cut out"),
        (9_000, 9_100, MADE + 3, ""),
    ]));
    annotated(&[
        (0, &marks(&[(12_000, 12_000, MADE, "")])),
        (1, &lines),
        (2, &marks(&[(1_810, 1_819, MADE + 4, "Ask Egon"), (7_290, 7_300, MADE + 5, "Is it so?")])),
    ])
}

/// A file a Paperwhite 12 wrote; here it is Elmer's.
const ELMERS: &[u8] = include_bytes!("../fixtures/sidecars/pw12_camus_reader1.azw3r");

fn elmers_notes(shift: u64) -> Vec<u8> {
    let places: Vec<_> = crate::krds::annotations(ELMERS)
        .unwrap()
        .iter()
        .map(|one| Some((one.start + shift, one.end + shift)))
        .collect();
    crate::krds::with_annotations(ELMERS, &places).unwrap()
}

/// A Kindle with the first version of the book on it, which Serena (2) holds,
/// with her sidecar beside it and Elmer's (3) put aside under the name the
/// book had then. Folio has the state of both.
struct Kindle {
    fixture: Fixture,
}

/// All a cut and a pass can leave behind in the two sidecars.
type Places = Vec<(Vec<u8>, u64)>;

impl Kindle {
    fn new(tag: &str, folio: &Folio) -> Kindle {
        let mut fixture = Fixture::new(&format!("places-{tag}"), &folio.server.url, false);
        fixture.config.keep_places = true;
        fixture.config.sdr_apply = false;
        let kindle = Kindle { fixture };
        fs::write(kindle.book(), FIRST).unwrap();
        fs::create_dir_all(kindle.live()).unwrap();
        fs::write(kindle.live().join("Book.azw3f"), page_file(0)).unwrap();
        fs::write(kindle.live().join("Book.azw3r"), notes_file(0)).unwrap();
        set_dir_mtimes(&kindle.live(), LIVE);
        slot(
            &kindle.fixture,
            "a",
            r#"{"version":1,"holder":"2","first":"2","stems":{"3":"Early title"}}"#,
        );
        let slot = fs::File::open(positions::slot_file(&kindle.fixture.config, "a").unwrap()).unwrap();
        crate::state::set_file_time(&slot, std::time::UNIX_EPOCH).unwrap();
        fs::create_dir_all(kindle.aside()).unwrap();
        fs::write(kindle.aside().join("Early title.azw3f"), page(40_000, 30_000)).unwrap();
        fs::write(kindle.aside().join("Early title.azw3r"), ELMERS).unwrap();
        set_dir_mtimes(&kindle.aside(), ASIDE);
        let mut state = State::default();
        let mut book = BookState {
            path: kindle.book(),
            sha256: sha256_hex(FIRST),
            // Long before anything was marked in it.
            came: 1,
            pushed_sdr_mtime: LIVE,
            live_reader: Some("2".into()),
            ..BookState::default()
        };
        book.slots.insert("3".into(), Marks { pushed_sdr_mtime: ASIDE, ..Marks::default() });
        state.books.insert("a".into(), book);
        state.save(&kindle.fixture.config.state_file).unwrap();
        kindle
    }

    fn book(&self) -> PathBuf {
        self.fixture.docs().join("Book.azw3")
    }

    fn live(&self) -> PathBuf {
        self.fixture.docs().join("Book.sdr")
    }

    fn aside(&self) -> PathBuf {
        positions::stash_dir(&self.fixture.config, "a", "3").unwrap()
    }

    fn kept(&self) -> PathBuf {
        positions::book_dir(&self.fixture.config, "a").unwrap()
    }

    /// The bytes and the date of every file of the two sidecars.
    fn places(&self) -> Places {
        [
            self.live().join("Book.azw3f"),
            self.live().join("Book.azw3r"),
            self.aside().join("Early title.azw3f"),
            self.aside().join("Early title.azw3r"),
        ]
        .iter()
        .map(|path| {
            let date = fs::metadata(path).unwrap().modified().unwrap();
            let date = date.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
            (fs::read(path).unwrap(), date)
        })
        .collect()
    }

    /// A pass that a cut ends at its `step`th step of the replacement.
    fn cut_at(&self, step: usize) -> bool {
        cut::STEPS.set(step);
        let hook = PANIC_HOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let ended = catch_unwind(AssertUnwindSafe(|| self.fixture.run()));
        drop(hook);
        cut::STEPS.set(0);
        ended.is_err()
    }

    /// Everything of a replacement that is done: the new file, the places in
    /// it, nothing left over.
    fn is_done(&self, what: &str) {
        assert_eq!(fs::read(self.book()).unwrap(), SECOND, "{what}");
        assert_eq!(self.places(), moved(100, 1), "{what}");
        assert!(!self.kept().join("places.json").exists(), "{what}");
        let book = self.fixture.state().books["a"].clone();
        assert_eq!((book.sha256, book.texts), (sha256_hex(SECOND), Default::default()), "{what}");
        assert_eq!(self.fixture.names(), ["Book.azw3", "Book.sdr"], "{what}");
    }
}

/// Only one test at a time ends its thread's work by a panic, which keeps
/// their messages apart.
static PANIC_HOOK: Mutex<()> = Mutex::new(());

/// The two sidecars with everything `shift` bytes further on, dated `later`
/// seconds after they were last written.
fn moved(shift: u64, later: u64) -> Places {
    vec![
        (page_file(shift), LIVE + later),
        (notes_file(shift), LIVE + later),
        (page(40_000 + shift, 30_000 + shift), ASIDE + later),
        (elmers_notes(shift), ASIDE + later),
    ]
}

fn own(reader: &str, version: &[u8]) -> (Option<String>, Option<String>) {
    (Some(reader.to_string()), Some(sha256_hex(version)))
}

#[test]
fn a_new_version_of_a_book_opens_on_the_same_words_for_every_reader() {
    let folio = Folio::new();
    let kindle = Kindle::new("move", &folio);
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty() && report.skipped.is_empty(), "{report:?}");
    assert_eq!((report.downloaded, folio.asked()), (1, 2), "one question for each reader");
    kindle.is_done("moved");
    // The files from before are there for a repair by hand.
    let before = kindle.kept().join("places.before");
    assert_eq!(fs::read(before.join("2/Book.azw3f")).unwrap(), page_file(0));
    assert_eq!(fs::read(before.join("2/Book.azw3r")).unwrap(), notes_file(0));
    assert_eq!(fs::read(before.join("3/Early title.azw3r")).unwrap(), ELMERS);
    assert_eq!(sdr::latest_mtime(&before.join("2")), Some(LIVE));

    // The next pass tells Folio, once, and says which text the places are in.
    assert!(folio.sent().is_empty());
    kindle.fixture.run();
    kindle.fixture.run();
    assert_eq!(folio.sent(), [own("2", SECOND), own("3", SECOND)]);
    assert_eq!(folio.asked(), 2);
    kindle.is_done("two passes later");
}

#[test]
fn a_cut_at_any_step_is_put_right_by_the_next_pass_and_nothing_is_moved_twice() {
    let mut steps = 0;
    for step in 1.. {
        let folio = Folio::new();
        let kindle = Kindle::new(&format!("cut-{step}"), &folio);
        if !kindle.cut_at(step) {
            steps = step - 1;
            break;
        }
        // What is there in this moment: the old file, or the new one with all
        // of the places in it.
        if fs::read(kindle.book()).unwrap() == SECOND {
            assert_eq!(kindle.places(), moved(100, 1), "new file, cut at {step}");
        }
        let report = kindle.fixture.run();
        assert!(report.errors.is_empty() && report.skipped.is_empty(), "cut at {step}: {report:?}");
        kindle.is_done(&format!("cut at {step}"));
        kindle.fixture.run();
        kindle.is_done(&format!("a pass after the cut at {step}"));
        let sent = folio.sent();
        assert_eq!(sent, [own("2", SECOND), own("3", SECOND)], "cut at {step}");
    }
    // Four copies, the plan, four files, the book, the state.
    assert_eq!(steps, 11);
}

#[test]
fn a_cut_while_an_earlier_one_is_put_right_is_put_right_too() {
    // All four files are moved, the book is not there yet. Then come four
    // steps back, and the eleven of a replacement.
    for second in 1..=15 {
        let folio = Folio::new();
        let kindle = Kindle::new(&format!("cut-twice-{second}"), &folio);
        assert!(kindle.cut_at(9));
        assert_eq!(kindle.places(), moved(100, 1));
        assert!(kindle.cut_at(second), "{second}");
        if fs::read(kindle.book()).unwrap() == SECOND {
            assert_eq!(kindle.places(), moved(100, 1), "second cut at {second}");
        }
        kindle.fixture.run();
        kindle.is_done(&format!("second cut at {second}"));
    }
}

#[test]
fn after_a_cut_the_old_file_has_its_old_places_again_also_without_a_network() {
    let folio = Folio::new();
    let mut kindle = Kindle::new("cut-offline", &folio);
    assert!(kindle.cut_at(7), "in the middle of the moves");
    assert_ne!(kindle.places(), moved(0, 0));
    kindle.fixture.config.server_url = "http://127.0.0.1:1".into();
    assert!(run_with_lock(&kindle.fixture.config, &kindle.fixture.lock_paths).is_err());
    assert_eq!(fs::read(kindle.book()).unwrap(), FIRST);
    assert_eq!(kindle.places(), moved(0, 0));
    kindle.fixture.config.server_url.clone_from(&folio.server.url);
    kindle.fixture.run();
    kindle.is_done("online again");
}

#[test]
fn a_book_another_reader_opens_after_a_cut_is_moved_once_for_both() {
    let folio = Folio::new();
    let kindle = Kindle::new("cut-swap", &folio);
    assert!(kindle.cut_at(9));
    // Elmer's sidecar comes back beside the book, its files under the book's
    // name of today, before any pass has put it right.
    assert_eq!(
        open_from_home(
            &kindle.fixture.config, &kindle.fixture.lock_paths, &kindle.book(), "3", Some("2"),
        ),
        Ok(Held::Swapped)
    );
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(fs::read(kindle.book()).unwrap(), SECOND);
    let serenas = positions::stash_dir(&kindle.fixture.config, "a", "2").unwrap();
    assert_eq!(fs::read(kindle.live().join("Book.azw3f")).unwrap(), page(40_100, 30_100));
    assert_eq!(fs::read(kindle.live().join("Book.azw3r")).unwrap(), elmers_notes(100));
    assert_eq!(fs::read(serenas.join("Book.azw3f")).unwrap(), page_file(100));
    assert_eq!(fs::read(serenas.join("Book.azw3r")).unwrap(), notes_file(100));
}

#[test]
fn a_cut_between_the_old_file_and_the_new_one_ends_right() {
    // With LIPC the old file is deleted first.
    let folio = Folio::new();
    let mut kindle = Kindle::new("cut-lipc", &folio);
    kindle.fixture.config.lipc = true;
    assert!(kindle.cut_at(10));
    assert!(!kindle.book().exists());
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    kindle.is_done("the file was gone");
}

#[test]
fn a_newer_version_after_a_cut_is_reached_from_the_text_the_places_are_in() {
    for (step, asked_from) in [(9, FIRST), (10, SECOND)] {
        let folio = Folio::new();
        let kindle = Kindle::new(&format!("cut-newer-{step}"), &folio);
        assert!(kindle.cut_at(step));
        folio.has(THIRD);
        kindle.fixture.run();
        assert_eq!(fs::read(kindle.book()).unwrap(), THIRD);
        let last = folio.server.last_body("POST", "/api/v1/books/a/places");
        assert_eq!(last["from"], sha256_hex(asked_from), "cut at {step}");
        assert_eq!(kindle.places()[0].0, page_file(5_100), "cut at {step}");
    }
}

#[test]
fn two_new_versions_in_a_row_move_the_places_once_each() {
    let folio = Folio::new();
    let mut kindle = Kindle::new("twice", &folio);
    // The first move must not make the book look read a moment ago.
    kindle.fixture.config.book_in_use_secs = 300;
    kindle.fixture.run();
    kindle.is_done("the second version");
    folio.has(THIRD);
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty() && report.skipped.is_empty(), "{report:?}");
    assert_eq!(fs::read(kindle.book()).unwrap(), THIRD);
    let places = kindle.places();
    assert_eq!(places[0], (page_file(5_100), LIVE + 2));
    assert_eq!(places[3], (elmers_notes(5_100), ASIDE + 2));
    // Each text got its own upload, and the last word is the third one.
    kindle.fixture.run();
    assert_eq!(
        folio.sent(),
        [own("2", SECOND), own("3", SECOND), own("2", THIRD), own("3", THIRD)]
    );
}

#[test]
fn a_book_somebody_opens_while_folio_is_asked_keeps_its_file_and_what_they_read() {
    let folio = Folio::new();
    let mut kindle = Kindle::new("opened", &folio);
    kindle.fixture.config.book_in_use_secs = 300;
    // Serena turns a page in the old version just now.
    let file = kindle.live().join("Book.azw3f");
    folio.says(move |question| {
        fs::write(&file, page(31_740, 13_000)).unwrap();
        answer(question)
    });
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.skipped, [("a".to_string(), Skip::BookInUse)]);
    assert_eq!((report.downloaded, fs::read(kindle.book()).unwrap()), (0, FIRST.to_vec()));
    let read = kindle.places();
    assert_eq!(read[0].0, page(31_740, 13_000));
    assert_eq!(read[1..], moved(0, 0)[1..], "nothing of anybody was moved");

    // Closed for a while, the page she is on now is what moves.
    folio.says(answer);
    set_dir_mtimes(&kindle.live(), LIVE + 50);
    let report = kindle.fixture.run();
    assert_eq!(report.downloaded, 1, "{report:?}");
    assert_eq!(kindle.places()[0], (page(31_840, 13_100), LIVE + 51));
}

#[test]
fn a_book_that_changes_by_a_page_is_not_moved_whatever_its_date_says() {
    // BOOK_IN_USE_SECS=0: only the bytes tell.
    let folio = Folio::new();
    let kindle = Kindle::new("changed", &folio);
    let live = kindle.live();
    folio.says(move |question| {
        fs::write(live.join("Book.azw3f"), page(31_740, 13_000)).unwrap();
        set_dir_mtimes(&live, LIVE);
        answer(question)
    });
    let report = kindle.fixture.run();
    assert_eq!((report.downloaded, report.errors.len()), (0, 0), "{report:?}");
    assert_eq!(kindle.places()[0].0, page(31_740, 13_000));
}

#[test]
fn no_place_is_moved_while_the_reader_is_in_front_and_folio_home_opens_nothing_meanwhile() {
    let folio = Folio::new();
    let mut kindle = Kindle::new("in-front", &folio);
    kindle.fixture.config.lipc = true;
    let refused = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&refused);
    let options = PassOptions {
        foreground: Some(Arc::new(move || {
            seen.lock().unwrap().push(being_replaced("a"));
            Some(lipc::APP_READER.to_string())
        })),
        ..kindle.fixture.options()
    };
    let report = run_pass(&kindle.fixture.config, &options).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.skipped, [("a".to_string(), Skip::BookInUse)]);
    assert_eq!((report.downloaded, kindle.places()), (0, moved(0, 0)));
    assert_eq!(*refused.lock().unwrap(), [true], "marked before the last look");
    // Nobody waited three times for this: a book in use waits as long as it is.
    for _ in 0..4 {
        run_pass(&kindle.fixture.config, &options).unwrap();
    }
    assert_eq!(fs::read(kindle.book()).unwrap(), FIRST);
}

#[test]
fn a_pause_during_the_question_leaves_everything_as_it_is() {
    let folio = Folio::new();
    let kindle = Kindle::new("pause", &folio);
    let pause = guard::pause_file(&kindle.fixture.config);
    let file = pause.clone();
    folio.says(move |question| {
        fs::write(&file, b"").unwrap();
        answer(question)
    });
    let report = kindle.fixture.run();
    assert!(report.halted && report.errors.is_empty(), "{report:?}");
    assert_eq!((fs::read(kindle.book()).unwrap(), kindle.places()), (FIRST.to_vec(), moved(0, 0)));
    fs::remove_file(pause).unwrap();
    folio.says(answer);
    kindle.fixture.run();
    kindle.is_done("after the pause");
}

#[test]
fn a_new_version_waits_for_two_passes_without_an_answer_and_comes_with_the_third() {
    let folio = Folio::new();
    let kindle = Kindle::new("silent", &folio);
    // A portal's page, an answer to another question, a proxy's 404.
    let bad: [(u16, &[u8]); 3] =
        [(200, b"<html>Sign in</html>"), (200, br#"{"offsets":[],"ranges":[]}"#), (404, b"not here")];
    for (pass, (status, body)) in bad.into_iter().enumerate() {
        folio.says(move |_| (status, body.to_vec()));
        let report = kindle.fixture.run();
        assert_eq!(kindle.places(), moved(0, 0), "pass {pass}");
        if pass < 2 {
            assert_eq!((report.downloaded, report.errors.len()), (0, 1), "pass {pass}: {report:?}");
            assert_eq!(fs::read(kindle.book()).unwrap(), FIRST, "pass {pass}");
        } else {
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert_eq!(fs::read(kindle.book()).unwrap(), SECOND);
        }
    }
    assert_eq!(folio.server.count("GET", "/api/v1/books/a/file"), 1, "downloaded once");
    assert!(!kindle.kept().join("places.json").exists());

    // The places still count in the first version. The third one finds them,
    // and has three passes of its own.
    folio.has(THIRD);
    let report = kindle.fixture.run();
    assert_eq!((report.downloaded, report.errors.len()), (0, 1), "{report:?}");
    folio.says(answer);
    kindle.fixture.run();
    assert_eq!(fs::read(kindle.book()).unwrap(), THIRD);
    assert_eq!(kindle.places(), moved(5_100, 1));
}

#[test]
fn a_version_folio_does_not_know_is_replaced_at_once_and_the_upload_says_which_text_it_is_in() {
    let folio = Folio::new();
    let kindle = Kindle::new("unknown", &folio);
    folio.says(|_| (404, br#"{"error":"unknown version"}"#.to_vec()));
    // A page that did not reach Folio before the new version came.
    let mut state = kindle.fixture.state();
    state.books.get_mut("a").unwrap().rejected_sdr_mtime = LIVE;
    state.books.get_mut("a").unwrap().pushed_sdr_mtime = 0;
    state.save(&kindle.fixture.config.state_file).unwrap();
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!((report.downloaded, kindle.places()), (1, moved(0, 0)));

    let mut state = kindle.fixture.state();
    state.books.get_mut("a").unwrap().rejected_sdr_mtime = 0;
    state.save(&kindle.fixture.config.state_file).unwrap();
    kindle.fixture.run();
    assert_eq!(folio.sent(), [own("2", FIRST)]);
    // Read in the new version: the page is of that one, the highlights are of
    // the first as ever, and Folio is told neither.
    set_dir_mtimes(&kindle.live(), LIVE + 900);
    kindle.fixture.run();
    assert_eq!(folio.sent()[1..], [(Some("2".to_string()), None)]);
}

#[test]
fn a_file_nobody_understands_is_left_alone_with_one_line_in_the_log_and_the_rest_moves() {
    // One log for all tests: see home.rs.
    let _alone = signals::WAKE_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let folio = Folio::new();
    let kindle = Kindle::new("unparsed", &folio);
    let strange = kindle.live().join("Book.azw3r");
    fs::write(&strange, b"no annotations of this firmware").unwrap();
    set_dir_mtimes(&kindle.live(), LIVE);
    *crate::log::CAPTURE.lock().unwrap() = Some(Vec::new());
    let report = kindle.fixture.run();
    let lines = crate::log::CAPTURE.lock().unwrap().take().unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let about = lines.iter().filter(|line| line.contains(strange.to_str().unwrap())).count();
    assert_eq!(about, 1, "{lines:?}");
    let places = kindle.places();
    assert_eq!(places[1], (b"no annotations of this firmware".to_vec(), LIVE));
    let expected = moved(100, 1);
    assert_eq!((&places[0], &places[2..]), (&expected[0], &expected[2..]));
}

#[test]
fn a_file_that_does_not_read_back_as_written_is_put_back_and_the_new_version_waits() {
    for file in 1..=4 {
        let folio = Folio::new();
        let kindle = Kindle::new(&format!("spoiled-{file}"), &folio);
        for pass in 1..=3 {
            cut::SPOIL.set(file);
            let report = kindle.fixture.run();
            assert_eq!(kindle.places(), moved(0, 0), "file {file}, pass {pass}");
            // A disk that never does it must not keep the new version away.
            assert_eq!(report.downloaded, u32::from(pass == 3), "file {file}, pass {pass}");
        }
        assert_eq!(fs::read(kindle.book()).unwrap(), SECOND);
        assert!(!kindle.kept().join("places.json").exists());
    }
}

#[test]
fn switched_off_a_new_version_leaves_the_sidecars_as_they_are_and_asks_nobody() {
    let folio = Folio::new();
    let mut kindle = Kindle::new("off", &folio);
    kindle.fixture.config.keep_places = false;
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty() && report.skipped.is_empty(), "{report:?}");
    assert_eq!((report.downloaded, folio.asked()), (1, 0));
    assert_eq!((fs::read(kindle.book()).unwrap(), kindle.places()), (SECOND.to_vec(), moved(0, 0)));
    assert!(!kindle.kept().join("places.before").exists());
    kindle.fixture.run();
    assert!(folio.sent().is_empty(), "nothing changed, nothing is sent");
}

#[test]
fn a_book_without_readers_of_its_own_keeps_its_place_too() {
    let folio = Folio::new();
    let kindle = Kindle::new("no-slot", &folio);
    fs::remove_dir_all(kindle.kept()).unwrap();
    let mut state = kindle.fixture.state();
    let book = state.books.get_mut("a").unwrap();
    (book.live_reader, book.slots) = (None, Default::default());
    state.save(&kindle.fixture.config.state_file).unwrap();
    assert!(kindle.cut_at(5));
    kindle.fixture.run();
    assert_eq!(fs::read(kindle.book()).unwrap(), SECOND);
    assert_eq!(fs::read(kindle.live().join("Book.azw3f")).unwrap(), page_file(100));
    assert_eq!(fs::read(kindle.live().join("Book.azw3r")).unwrap(), notes_file(100));
    kindle.fixture.run();
    assert_eq!(folio.sent(), [(None, Some(sha256_hex(SECOND)))]);
}

#[test]
fn more_places_than_one_question_takes_come_back_in_their_order() {
    let folio = Folio::new();
    let kindle = Kindle::new("many", &folio);
    let many = |shift: u64| {
        let underlines: Vec<Mark> =
            (0..2_500).map(|n| (10_000 + n * 20 + shift, 10_010 + n * 20 + shift, MADE + n as i64, "")).collect();
        let notes: Vec<Mark> =
            (0..2_100).map(|n| (10_005 + n * 20 + shift, 10_010 + n * 20 + shift, MADE + n as i64, "x")).collect();
        annotated(&[(1, &underlines), (2, &notes)])
    };
    fs::write(kindle.live().join("Book.azw3r"), many(0)).unwrap();
    set_dir_mtimes(&kindle.live(), LIVE);
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(fs::read(kindle.live().join("Book.azw3r")).unwrap() == many(100));
}

#[test]
fn notes_stay_on_their_underline_and_two_without_words_do_not_fall_on_one_place() {
    let folio = Folio::new();
    let kindle = Kindle::new("notes", &folio);
    let file = kindle.live().join("Book.azw3r");
    let before = annotated(&[
        (1, &[(1_000, 1_100, 1, ""), (2_000, 2_100, 2, "")]),
        (2, &[(1_090, 1_100, 3, "one"), (2_090, 2_100, 4, "two"), (7_010, 7_020, 5, "three"), (7_500, 7_520, 6, "four")]),
    ]);
    fs::write(&file, before).unwrap();
    set_dir_mtimes(&kindle.live(), LIVE);
    // The one word a note was made on is found somewhere else, or not at all.
    folio.says(|question| {
        let (status, body) = answer(question);
        let mut body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        if let Some(ranges) = body["ranges"].as_array_mut().filter(|ranges| ranges.len() == 6) {
            ranges[2] = serde_json::json!([50, 60]);
            ranges[3] = serde_json::Value::Null;
        }
        (status, body.to_string().into_bytes())
    });
    kindle.fixture.run();
    let expected = annotated(&[
        (1, &[(1_100, 1_200, 1, ""), (2_100, 2_200, 2, "")]),
        (2, &[(1_190, 1_200, 3, "one"), (2_190, 2_200, 4, "two"), (7_100, 7_101, 5, "three"), (7_101, 7_102, 6, "four")]),
    ]);
    assert_eq!(api::hex(&fs::read(&file).unwrap()), api::hex(&expected));
}

#[test]
fn a_removed_book_that_comes_again_as_a_new_version_opens_on_the_same_words() {
    let dir = std::env::temp_dir().join(format!("kindled-places-again-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("Book.azw3f"), page_file(0)).unwrap();
    fs::write(dir.join("Book.azw3r"), notes_file(0)).unwrap();
    let bundle = sdr::pack(&dir, sdr::MAX_BUNDLE_BYTES).unwrap().unwrap();
    fs::remove_dir_all(&dir).unwrap();
    let mut listed = manifest(SECOND);
    listed["items"][0]["reading_state"] = summary(&bundle, LIVE);
    let silent = Arc::new(AtomicU16::new(1));
    let first = Arc::clone(&silent);
    let server = TestServer::start_with(move |request| {
        let (status, body) = match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(listed.clone()),
            ("GET", p) if p.ends_with("file") => (200, SECOND.to_vec()),
            ("GET", p) if p.ends_with("reading_state") => {
                let text = format!("X-Book-Sha256: {}\r\n", sha256_hex(FIRST));
                return (200, text, bundle.clone());
            }
            // The first pass gets no answer.
            ("POST", p) if p.ends_with("places") && first.swap(0, Ordering::SeqCst) == 1 => {
                (403, Vec::new())
            }
            ("POST", p) if p.ends_with("places") => {
                answer(&serde_json::from_slice(&request.body).unwrap())
            }
            ("PUT", _) => put_reply(200, request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        };
        (status, String::new(), body)
    });
    let mut fixture = restoring("places-again", &server.url, false);
    fixture.config.keep_places = true;
    assert_eq!(fixture.run().downloaded, 0);
    assert!(!fixture.docs().join("Book.azw3").exists());
    let report = fixture.run();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let live = fixture.docs().join("Book.sdr");
    assert_eq!(fs::read(live.join("Book.azw3f")).unwrap(), page_file(100));
    assert_eq!(fs::read(live.join("Book.azw3r")).unwrap(), notes_file(100));
    assert!(fixture.state().books["a"].texts.is_empty());
}

/// A moment after everything that was there when the test began.
fn just_now() -> i64 {
    (unix_now() + 5) * 1000
}

#[test]
fn a_highlight_whose_words_are_gone_stays_on_the_kindle_until_folio_has_it() {
    let folio = Folio::new();
    let kindle = Kindle::new("unsent", &folio);
    // Made since the last upload, and the next ones are refused.
    set_dir_mtimes(&kindle.live(), LIVE + 7);
    folio.takes.store(403, Ordering::SeqCst);
    let report = kindle.fixture.run();
    assert_eq!(report.downloaded, 0, "{report:?}");
    assert_eq!(fs::read(kindle.book()).unwrap(), FIRST);
    assert_eq!(kindle.places()[1], (notes_file(0), LIVE + 7));

    // Folio takes it: then, and not before, it goes from here.
    folio.takes.store(200, Ordering::SeqCst);
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.downloaded, 1);
    assert_eq!(kindle.places()[1], (notes_file(100), LIVE + 8));
    assert_eq!(kindle.places()[0], (page_file(100), LIVE + 8));
    let last = folio.sent().pop().unwrap();
    assert_eq!(last, own("2", FIRST), "sent with the version it was made in");
    assert_eq!(kindle.fixture.state().books["a"].pushed_sdr_mtime, LIVE + 7);
}

#[test]
fn a_folio_that_never_takes_a_highlight_costs_the_new_version_nothing_but_its_places() {
    let folio = Folio::new();
    let kindle = Kindle::new("never-sent", &folio);
    set_dir_mtimes(&kindle.live(), LIVE + 7);
    folio.takes.store(403, Ordering::SeqCst);
    let downloads: Vec<u32> = (0..3).map(|_| kindle.fixture.run().downloaded).collect();
    assert_eq!(downloads, [0, 0, 1]);
    assert_eq!(fs::read(kindle.book()).unwrap(), SECOND);
    assert_eq!(kindle.places()[1], (notes_file(0), LIVE + 7));
}

#[test]
fn a_sidecar_folio_refuses_for_good_keeps_its_own_highlights_and_nobody_elses() {
    // A reader who was deleted there, and a bundle it calls too large.
    for status in [422, 413] {
        let folio = Folio::new();
        let kindle = Kindle::new(&format!("refused-{status}"), &folio);
        *folio.refuses.lock().unwrap() = Some(("3", status));
        fs::write(kindle.aside().join("Early title.azw3r"), notes_file(0)).unwrap();
        set_dir_mtimes(&kindle.aside(), ASIDE + 7);
        // The first pass does it: waiting would change nothing.
        let report = kindle.fixture.run();
        assert_eq!(report.downloaded, 1, "{status}: {report:?}");
        assert_eq!(fs::read(kindle.book()).unwrap(), SECOND, "{status}");
        let places = kindle.places();
        assert_eq!(places[..2], moved(100, 1)[..2], "{status}: Serena's");
        assert_eq!(places[2], (page(40_100, 30_100), ASIDE + 8), "{status}: Elmer's page");
        assert_eq!(places[3], (notes_file(0), ASIDE + 7), "{status}: Elmer's highlights");

        // Folio knows him again: the next version finds them by their words.
        *folio.refuses.lock().unwrap() = None;
        folio.has(THIRD);
        kindle.fixture.run();
        assert_eq!(kindle.places()[3].0, notes_file(5_100), "{status}");
    }
}

#[test]
fn a_book_whose_places_cannot_be_written_is_marked_until_its_new_file_is_there() {
    let folio = Folio::new();
    let kindle = Kindle::new("mark", &folio);
    for _ in 0..2 {
        cut::SPOIL.set(1);
        assert_eq!(kindle.fixture.run().downloaded, 0);
    }
    // The third time it is replaced with nothing moved. What the pass holds
    // while it places the file has to keep Folio Home off the book.
    let config = &kindle.fixture.config;
    let (client, options) = (Client::new(config), kindle.fixture.options());
    let halt = Halt::new(config, &options);
    let item = manifest_of(manifest(SECOND)).items.remove(0);
    let mut state = kindle.fixture.state();
    let mut book = state.books["a"].clone();
    let mut report = SyncReport::default();
    let _alone = DL_MARK_TEST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    cut::SPOIL.set(1);
    let kept = crate::sync::places::keep(
        config, &client, &halt, &mut state, &item, &kindle.book(), &mut book, &mut report,
    )
    .unwrap();
    assert_eq!(kindle.places(), moved(0, 0));
    assert!(being_replaced("a"));
    drop(kept);
    assert!(!being_replaced("a"));
}

#[test]
fn a_highlight_made_while_the_new_version_came_down_is_sent_before_its_file_changes() {
    let folio = Folio::new();
    let kindle = Kindle::new("meanwhile", &folio);
    // The light phase is over. She marks a passage the new version has not got
    // and closes the book, long enough ago when the download ends.
    let live = kindle.live();
    *folio.meanwhile.lock().unwrap() = Some(Box::new(move || {
        let new = annotated(&[(1, &[(7_400, 7_450, MADE + 9, "")])]);
        fs::write(live.join("Book.azw3r"), new).unwrap();
        set_dir_mtimes(&live, LIVE + 40);
    }));
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!((report.downloaded, report.pushed_states), (1, 1));
    assert_eq!(folio.sent(), [own("2", FIRST)]);
    // The one highlight of the file is gone from it, and with it the tree.
    assert_eq!(kindle.places()[1], (annotated(&[]), LIVE + 41));
    let requests = folio.server.requests.lock().unwrap();
    let sent = requests.iter().rfind(|request| request.method == "PUT").unwrap();
    let copy = kindle.fixture.root.join("sent.sdr");
    sdr::unpack(&sent.body, &copy).unwrap();
    let marks = crate::krds::annotations(&fs::read(copy.join("Book.azw3r")).unwrap()).unwrap();
    assert_eq!((marks[0].start, marks[0].end), (7_400, 7_450));
}

#[test]
fn with_uploads_off_no_highlight_leaves_the_kindle_and_all_of_them_wait_for_a_later_version() {
    let folio = Folio::new();
    let mut kindle = Kindle::new("push-off", &folio);
    kindle.fixture.config.sdr_push = false;
    set_dir_mtimes(&kindle.live(), LIVE + 7);
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!((report.downloaded, folio.sent().len()), (1, 0));
    let places = kindle.places();
    assert_eq!(places[0], (page_file(100), LIVE + 8), "the page moves");
    assert_eq!(places[1], (notes_file(0), LIVE + 7), "nothing in here does");
    assert_eq!(places[3], (elmers_notes(100), ASIDE + 1), "Elmer loses nothing");

    // Uploads on again: the page is asked for from the second version, and
    // the highlights from the first.
    kindle.fixture.config.sdr_push = true;
    folio.has(THIRD);
    kindle.fixture.run();
    let places = kindle.places();
    assert_eq!((&places[0].0, &places[1].0), (&page_file(5_100), &notes_file(5_100)));
}

#[test]
fn after_a_version_that_moved_nothing_old_and_new_highlights_are_each_moved_from_their_own() {
    let folio = Folio::new();
    let kindle = Kindle::new("two-texts", &folio);
    folio.says(|_| (404, br#"{"error":"unknown version"}"#.to_vec()));
    kindle.fixture.run();
    assert_eq!(fs::read(kindle.book()).unwrap(), SECOND);
    // She reads on in the second version and marks something. The Kindle writes
    // both files anew, and the old highlights with their old offsets.
    fs::write(kindle.live().join("Book.azw3f"), page(31_740, 14_000)).unwrap();
    fs::write(
        kindle.live().join("Book.azw3r"),
        notes_with(0, Some((800, 850, just_now()))),
    )
    .unwrap();
    set_dir_mtimes(&kindle.live(), LIVE + 900);

    folio.says(answer);
    folio.has(THIRD);
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let places = kindle.places();
    assert_eq!(places[0].0, page(36_740, 19_000), "5000 on from the second");
    let marks = crate::krds::annotations(&places[1].0).unwrap();
    let lines: Vec<_> = marks
        .iter()
        .filter(|one| one.kind == crate::krds::Kind::Underline)
        .map(|one| (one.start, one.end))
        .collect();
    // 5000 for the one made in the second, 5100 for those of the first.
    assert_eq!(lines, [(5_800, 5_850), (6_265, 6_919), (14_100, 14_200)]);
    // From here on all of them are of the third.
    kindle.fixture.run();
    assert!(folio.sent().contains(&own("2", THIRD)), "{:?}", folio.sent());
}

#[test]
fn a_file_that_was_not_understood_is_not_taken_for_one_that_was_moved() {
    let folio = Folio::new();
    let kindle = Kindle::new("half-read", &folio);
    let file = kindle.live().join("Book.azw3r");
    fs::write(&file, b"no annotations of this firmware").unwrap();
    set_dir_mtimes(&kindle.live(), LIVE);
    kindle.fixture.run();
    assert_eq!(kindle.places()[0].0, page_file(100));
    // The same highlights as ever, in a form that is known.
    fs::write(&file, notes_file(0)).unwrap();
    set_dir_mtimes(&kindle.live(), LIVE + 1);
    folio.has(THIRD);
    kindle.fixture.run();
    let places = kindle.places();
    assert_eq!((&places[0].0, &places[1].0), (&page_file(5_100), &notes_file(5_100)));
}

#[test]
fn highlights_from_before_anybody_took_note_of_the_versions_are_left_as_they_are() {
    let folio = Folio::new();
    let kindle = Kindle::new("legacy", &folio);
    // The state of an older kindled, which may have replaced the book since.
    let mut state = kindle.fixture.state();
    state.books.get_mut("a").unwrap().came = 0;
    state.save(&kindle.fixture.config.state_file).unwrap();
    let before = notes_with(0, Some((800, 850, just_now())));
    fs::write(kindle.live().join("Book.azw3r"), before).unwrap();
    set_dir_mtimes(&kindle.live(), LIVE);
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let places = kindle.places();
    assert_eq!(places[0].0, page_file(100));
    // Only the one that was made in the file that was there is of a version
    // that is known.
    assert_eq!(places[1].0, notes_with(0, Some((900, 950, made_first(&places[1].0)))));
    assert_eq!(places[3].0, ELMERS);
    // And Folio is not told that they were.
    kindle.fixture.run();
    let nameless = |reader: &str| (Some(reader.to_string()), None);
    assert_eq!(folio.sent(), [nameless("2"), nameless("3")]);
}

/// When the first underline of a file was made.
fn made_first(bytes: &[u8]) -> i64 {
    let marks = crate::krds::annotations(bytes).unwrap();
    marks.iter().find(|one| one.kind == crate::krds::Kind::Underline).unwrap().made
}

#[test]
fn a_book_folio_home_opens_at_this_moment_is_not_replaced_whether_or_not_anything_moves() {
    for (case, known) in [("moves", true), ("moves-nothing", false)] {
        let folio = Folio::new();
        let kindle = Kindle::new(&format!("tapped-{case}"), &folio);
        if !known {
            folio.says(|_| (404, br#"{"error":"unknown version"}"#.to_vec()));
        }
        let tap = announce_opening("a");
        for _ in 0..4 {
            let report = kindle.fixture.run();
            assert_eq!(report.skipped, [("a".to_string(), Skip::BookInUse)], "{case}");
            assert_eq!((report.downloaded, report.errors.len()), (0, 0), "{case}");
        }
        assert_eq!(kindle.places(), moved(0, 0), "{case}");
        // The Kindle took the launch: the reader is about to come up.
        tap.accepted();
        assert_eq!(kindle.fixture.run().downloaded, 0, "{case}");
        // Another tap, which the Kindle did not take.
        drop(announce_opening("a"));
        assert_eq!(kindle.fixture.run().downloaded, 1, "{case}");
    }
}

#[test]
fn a_tap_on_a_book_after_a_cut_puts_its_places_right_first() {
    let folio = Folio::new();
    let kindle = Kindle::new("cut-tap", &folio);
    let (config, locks) = (&kindle.fixture.config, &kindle.fixture.lock_paths);
    let mut options = SwapOptions { pass_lock_paths: locks.clone(), ..home_options(locks) };
    let ready = |options: &SwapOptions, own_pass| {
        crate::sync::places::ready(config, options, &|| false, own_pass, "a")
    };
    assert!(ready(&options, false), "nothing was cut short");
    assert!(kindle.cut_at(9));
    assert_eq!(kindle.places(), moved(100, 1));

    // A pass of another kindled may be in the middle of just this. One of this
    // process would have been seen by its mark.
    let pass = lock::acquire(locks);
    assert!(matches!(pass, PassLock::Held(_)));
    assert!(!ready(&options, false));
    assert_eq!(kindle.places(), moved(100, 1));
    assert!(ready(&options, true));
    assert_eq!(kindle.places(), moved(0, 0));
    drop(pass);
    assert!(ready(&options, false));

    // With the new file there it is right as it is.
    assert!(kindle.cut_at(10));
    options.foreground = Some(Arc::new(|| Some(lipc::APP_READER.to_string())));
    assert!(ready(&options, false));
    assert_eq!((fs::read(kindle.book()).unwrap(), kindle.places()), (SECOND.to_vec(), moved(100, 1)));
    kindle.fixture.run();
    kindle.is_done("after the tap");
}

#[test]
fn without_a_network_and_so_without_a_pass_the_old_places_come_back() {
    let folio = Folio::new();
    let kindle = Kindle::new("cut-no-pass", &folio);
    assert!(kindle.cut_at(7));
    let config = &kindle.fixture.config;
    let locks = &kindle.fixture.lock_paths;
    let recover = || {
        let browser = |_| Some(lipc::APP_BROWSER.to_string());
        crate::sync::places::recover_now(config, locks, &sdr_locks(locks), &|| false, &browser);
    };
    let pass = lock::acquire(locks);
    recover();
    assert_ne!(kindle.places(), moved(0, 0), "a pass of another kindled is at work");
    drop(pass);
    recover();
    assert_eq!(kindle.places(), moved(0, 0));
}

#[test]
fn a_book_that_was_read_in_after_a_cut_keeps_what_is_new_and_gets_its_old_places_back() {
    let folio = Folio::new();
    let kindle = Kindle::new("cut-read", &folio);
    assert!(kindle.cut_at(9));
    // Before anybody put it right the old book was opened and marked: the reader
    // wrote what it had loaded, and one more, which is of the old text.
    let marked = notes_with(100, Some((500, 550, MADE + 9)));
    fs::write(kindle.live().join("Book.azw3r"), marked).unwrap();
    set_dir_mtimes(&kindle.live(), LIVE + 60);
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(fs::read(kindle.book()).unwrap(), SECOND);
    let places = kindle.places();
    assert_eq!(places[0].0, page_file(100));
    assert_eq!(places[1].0, notes_with(100, Some((600, 650, MADE + 9))), "each moved once");
    // The highlight the move had left out is in the files from before, which no
    // later move takes away.
    let kept = || fs::read(kindle.kept().join("places.kept/2/Book.azw3r")).unwrap();
    assert_eq!(kept(), notes_file(0));
    folio.has(THIRD);
    kindle.fixture.run();
    assert_eq!(fs::read(kindle.book()).unwrap(), THIRD);
    assert_eq!(kept(), notes_file(0));
}

#[test]
fn a_highlight_whose_end_folio_cannot_tell_is_not_taken_for_one_that_is_gone() {
    let folio = Folio::new();
    let kindle = Kindle::new("no-end", &folio);
    folio.says(|question| {
        let (status, body) = answer(question);
        let mut body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        // An arrow: the same words by its letters, of which it has none.
        if question["ranges"][0] == serde_json::json!([1_165, 1_819]) {
            body["ranges"][0] = serde_json::json!([1_265, 1_265]);
        }
        (status, body.to_string().into_bytes())
    });
    let report = kindle.fixture.run();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let places = kindle.places();
    assert_eq!((&places[0].0, &places[1].0), (&page_file(100), &notes_file(0)));
    // They are still known to be of the first version.
    folio.says(answer);
    folio.has(THIRD);
    kindle.fixture.run();
    let places = kindle.places();
    assert_eq!((&places[0].0, &places[1].0), (&page_file(5_100), &notes_file(5_100)));
}

#[test]
fn highlights_follow_their_words_through_any_number_of_new_versions() {
    // More of them than versions are remembered.
    let folio = Folio::new();
    let kindle = Kindle::new("often", &folio);
    folio.says(|question| {
        let on = |at: &serde_json::Value| at.as_u64().unwrap() + 10;
        let offsets: Vec<_> = question["offsets"].as_array().unwrap().iter().map(on).collect();
        let offsets: Vec<_> = offsets.iter().map(|at| serde_json::json!({ "at": at })).collect();
        let ranges = question["ranges"].as_array().unwrap().iter();
        let ranges: Vec<_> = ranges.map(|range| [on(&range[0]), on(&range[1])]).collect();
        json(serde_json::json!({ "offsets": offsets, "ranges": ranges }))
    });
    for (time, version) in [SECOND, THIRD].into_iter().cycle().take(12).enumerate() {
        folio.has(version);
        let report = kindle.fixture.run();
        assert_eq!((report.downloaded, report.errors.len()), (1, 0), "{time}: {report:?}");
    }
    assert_eq!(kindle.places()[3].0, elmers_notes(120));
}
