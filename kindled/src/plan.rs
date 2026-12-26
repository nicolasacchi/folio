//! `kindled sync --dry-run`: fetch the manifest and print what a real pass
//! would do, item by item.
//!
//! Strictly read-only: it takes NO pass lock (that would create a file
//! outside the userstore), writes NO state, does no chmod, no log
//! rotation, no scratch sweep, and spawns NO process. The only network
//! traffic is the manifest GET. The decisions come from the same `plan`
//! functions the real pass executes (`sync::download_plan` etc.), so the
//! output cannot drift from the behaviour.

use std::collections::HashSet;

use crate::api::{Client, Manifest};
use crate::config::Config;
use crate::guard;
use crate::state::{BookState, Marks, State};
use crate::sync::{self, DownloadPlan, Mode, PushPlan, ThumbnailPlan};
use crate::{device, positions, sdr, vocabulary};

/// Fetch the manifest and print the plan. `Err` only when no plan could be
/// made (guard failed, manifest unreachable).
pub fn run(config: &Config) -> Result<(), String> {
    guard::userstore_check(config).map_err(|reason| format!("userstore guard: {reason}"))?;
    for line in plan_lines(config, device::firmware_version().as_deref())? {
        println!("{line}");
    }
    Ok(())
}

/// Everything `run` does after the userstore guard: fetch the manifest,
/// load the state, describe. Split out so tests can run it against a local
/// server (the guard needs a real second filesystem).
pub fn plan_lines(config: &Config, firmware: Option<&str>) -> Result<Vec<String>, String> {
    let manifest = Client::new(config).manifest().map_err(|e| e.to_string())?;
    let state = State::load(&config.state_file);
    Ok(describe(config, &manifest, &state, firmware, unix_now()))
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The plan as lines of text.
pub fn describe(
    config: &Config,
    manifest: &Manifest,
    state: &State,
    firmware: Option<&str>,
    device_now: i64,
) -> Vec<String> {
    let mut out = vec!["dry run: nothing is written, locked or spawned".to_string()];
    let local_pause = guard::locally_paused(config);
    if local_pause {
        out.push(format!(
            "local pause: {} exists - a real pass would stop before any network",
            guard::pause_file(config).display()
        ));
    }
    let (mode, record_firmware) = sync::decide_mode(config, manifest, state, firmware);
    let skew = manifest.clock_skew_secs(device_now);
    out.push(format!(
        "manifest: version {}, {} item(s), {} removal(s), server paused flag: {}",
        manifest.version.map_or("-".to_string(), |v| v.to_string()),
        manifest.items.len(),
        manifest.removals.len(),
        manifest.paused
    ));
    out.push(match skew {
        Some(secs) => format!("clock skew: {secs}s (device minus server)"),
        None => "clock skew: unknown (manifest has no generated_at)".to_string(),
    });
    out.push(format!("features: {}", sync::features(config)));
    match &mode {
        Mode::Normal => {}
        Mode::Paused => {
            out.push("mode: PAUSED by the server - only the status report would be sent".into());
        }
        Mode::Frozen(message) => {
            out.push(format!("mode: FROZEN - {message}"));
            out.push("only the status report (with that message) would be sent".into());
        }
    }
    if local_pause || !mode.writes_allowed() {
        out.push("no download, removal, sidecar, thumbnail or lipc action would run".into());
        return finish(out, manifest);
    }
    if let Some(now) = record_firmware {
        out.push(format!("first successful pass would record firmware {now:?}"));
    }

    let clock_trusted = sync::clock_ok(skew);
    // A tracked orphan that is a new item's book is handed over first.
    let readopted = sync::readoptions(config, manifest, state);
    let handed_over;
    let state = if readopted.is_empty() {
        state
    } else {
        for (orphan_id, item_id) in &readopted {
            out.push(format!("orphan {orphan_id}: re-adopt as item {item_id} (same name, size and sha256)"));
        }
        let mut copy = state.clone();
        sync::apply_readoptions(&mut copy, &readopted);
        handed_over = copy;
        &handed_over
    };
    let clashes = sync::collisions(config, manifest, state);

    // Phase 1: the light work, for books already on the device.
    out.push("phase 1: reading state of the books already on the device".into());
    let mut synced: HashSet<&str> = HashSet::new();
    for (index, item) in manifest.items.iter().enumerate() {
        let Some(book) = state.books.get(&item.id) else { continue };
        // The same filter as the pass: a book whose sidecar is about to move
        // to a new stem is handled after its download, in phase 2.
        if clashes.items.contains(&index)
            || !book.path.exists()
            || !sync::is_contained(&config.document_dir, &book.path)
            || sync::leaves_its_sidecar(config, state, item)
        {
            continue;
        }
        synced.insert(item.id.as_str());
        out.push(format!("item {} {:?}", item.id, item.title));
        let owner = sync::owner_to_name(config, manifest, item);
        item_lines(&mut out, config, Some(book), book, item, clock_trusted, owner);
    }
    if manifest.clippings_url.is_some() && config.clippings {
        match sync::clippings_pending(config, state) {
            Some(mtime) => out.push(format!("clippings: upload (mtime {mtime})")),
            None => out.push("clippings: nothing new".into()),
        }
    }
    if config.vocabulary {
        out.push(match (&manifest.vocabulary_url, vocabulary::plan(config, state)) {
            (None, _) => "vocabulary: this Folio does not take it".into(),
            (_, vocabulary::Plan::Nothing) => "vocabulary: nothing new".into(),
            (_, vocabulary::Plan::Busy) => "vocabulary: SKIP, the Kindle is writing it".into(),
            (_, vocabulary::Plan::Unfit { bytes, .. }) => {
                format!("vocabulary: SKIP, {bytes} bytes are too few or too many")
            }
            (_, vocabulary::Plan::Send { mtime, .. }) => format!("vocabulary: upload (mtime {mtime})"),
        });
    }

    // Phase 2: downloads, replacements, adoptions, then removals.
    out.push("phase 2: downloads and removals".into());
    for (index, item) in manifest.items.iter().enumerate() {
        let head = format!("item {} {:?} -> {}", item.id, item.title, item.filename);
        let Some(destination) = sync::contained_join(&config.document_dir, &item.filename) else {
            out.push(format!("{head}: SKIP unsafe_path"));
            continue;
        };
        if clashes.items.contains(&index) {
            out.push(format!("{head}: SKIP filename_collision"));
            continue;
        }
        let existing = state.books.get(&item.id);
        let mut book: BookState = existing.cloned().unwrap_or_default();
        match sync::download_plan(config, existing, item, &destination) {
            DownloadPlan::Keep => out.push(format!("{head}: keep (up to date)")),
            DownloadPlan::Adopt => {
                out.push(format!("{head}: adopt the file already there (size and sha256 match)"));
                book.path = destination.clone();
                item_lines(&mut out, config, None, &book, item, clock_trusted, None);
            }
            DownloadPlan::Skip(reason) => {
                out.push(format!("{head}: SKIP {}", reason.as_str()));
                let part = crate::api::partial_path(&destination);
                if reason == sync::Skip::LowSpace && std::fs::symlink_metadata(&part).is_ok_and(|m| m.is_file()) {
                    out.push("  would drop the partial download to free space".into());
                }
            }
            DownloadPlan::Download { replaces } => {
                out.push(format!(
                    "{head}: {} {} bytes{}",
                    if replaces { "replace" } else { "download" },
                    item.size,
                    if config.lipc { " (+ lipc rescan)" } else { "" }
                ));
                // A book that comes without a sidecar of its own gets it back
                // from the server first; what came back is not exchanged again.
                if sync::goes_along(config, existing, &destination).is_some() {
                    out.push("  sidecar: goes along to the new file name".into());
                }
                for wanted in sync::restore_plan(config, &manifest.readers, item, existing, &destination) {
                    let whose = wanted.reader.as_deref();
                    out.push(format!(
                        "  sidecar: restore the server's reading state{} {} (mtime {})",
                        whose.map(|reader| format!(" of reader {reader}")).unwrap_or_default(),
                        if wanted.live { "before the book is placed" } else { "and put it aside" },
                        wanted.mtime
                    ));
                    if wanted.live {
                        book.set_marks(Marks {
                            applied_sdr_mtime: wanted.mtime,
                            ..Marks::default()
                        });
                    }
                }
                if !synced.contains(item.id.as_str()) {
                    book.path = destination.clone();
                    item_lines(&mut out, config, None, &book, item, clock_trusted, None);
                }
            }
        }
    }

    for (index, removal) in manifest.removals.iter().enumerate() {
        let head = format!("removal {} {:?}", removal.id, removal.filename);
        let Some(path) = sync::removal_target(config, state, removal) else {
            out.push(format!("{head}: SKIP unsafe_path"));
            continue;
        };
        if !config.removals {
            out.push(format!("{head}: SKIP removals_off"));
        } else if clashes.removals.contains(&index) {
            out.push(format!("{head}: SKIP filename_collision"));
        } else {
            // Reader positions: every sidecar put aside goes with the book,
            // after the same final push.
            let aside = positions::local(config, &removal.id).stashed.len();
            out.push(format!(
                "{head}: remove {} + sidecar{}{}{}, then ack",
                path.display(),
                if aside > 0 { format!(" + {aside} sidecar(s) put aside") } else { String::new() },
                // Only a cover this daemon installed (recorded in state).
                if config.thumbnails
                    && state.books.get(&removal.id).is_some_and(|b| b.thumbnail_filename.is_some())
                {
                    " + thumbnail"
                } else {
                    ""
                },
                if config.sdr_push { " (push newer reading state first)" } else { "" }
            ));
        }
    }

    if config.home {
        out.push(crate::home_cache::plan_line(&crate::home_cache::plan(
            config, manifest, state,
        )));
    }

    finish(out, manifest)
}

/// The cover and sidecar decisions for one item whose book `book.path`
/// holds (or will hold). `existing` is the state entry, when there is one;
/// `owner` the reader a pass would first name holder of its live sidecar
/// (`sync::owner_to_name`).
fn item_lines(
    out: &mut Vec<String>,
    config: &Config,
    existing: Option<&BookState>,
    book: &BookState,
    item: &crate::api::ManifestItem,
    clock_trusted: bool,
    owner: Option<&str>,
) {
    match sync::thumbnail_plan(config, existing.or(Some(book)), item) {
        ThumbnailPlan::None => {}
        ThumbnailPlan::Install => out.push("  thumbnail: install".into()),
        ThumbnailPlan::Skip(reason) => out.push(format!("  thumbnail: SKIP {}", reason.as_str())),
    }
    let sdr_dir = sdr::sdr_dir_for(&book.path);
    // Reader positions, read without the sidecar lock (the dry-run takes no
    // lock): whose the live sidecar is and what is put aside. A book without
    // a slot has no holder, and its lines are the ones they always were.
    let Some(mut seen) = positions::current(config, &item.id) else {
        out.push(
            "  sidecar: reader positions of this book are unsettled (an unfinished swap, or a \
             slot this kindled cannot read); a real pass settles that before anything else"
                .into(),
        );
        return;
    };
    if let Some(owner) = owner {
        out.push(format!(
            "  reader positions: reader {owner} (the owner) is named holder of the live sidecar"
        ));
        seen.holder = Some(owner.to_string());
        seen.first = Some(owner.to_string());
    }
    // The marks follow the holder exactly as a pass would move them.
    let mut book = book.clone();
    book.follow_holder(seen.holder.as_deref(), seen.first.as_deref());
    let (server, whose) = match seen.holder.as_deref() {
        Some(holder) => (item.reading_states.get(holder), format!(" of reader {holder}")),
        None => (item.reading_state.as_ref(), String::new()),
    };
    let server_mtime = server.map(|s| s.mtime);
    let opened = positions::opened_at(config, &item.id);
    let rs = sync::reading_state_plan(config, &book, &sdr_dir, server_mtime, clock_trusted, opened);
    if let Some(mtime) = rs.push {
        out.push(format!("  sidecar: push local reading state{whose} (mtime {mtime})"));
    }
    if rs.rejected {
        out.push("  sidecar: no push, the server refused this version".into());
    }
    if let Some(mtime) = rs.apply {
        out.push(format!("  sidecar: apply server reading state{whose} (mtime {mtime})"));
    }
    for reason in &rs.skipped {
        out.push(format!("  sidecar: SKIP {}", reason.as_str()));
    }
    for (reader, mtime) in &seen.aside {
        let marks = book.slots.get(reader).copied().unwrap_or_default();
        match sync::push_plan(config, &marks, *mtime) {
            PushPlan::Nothing => {}
            PushPlan::Push(mtime) => out.push(format!(
                "  sidecar put aside: push reading state of reader {reader} (mtime {mtime})"
            )),
            PushPlan::Refused { .. } => out.push(format!(
                "  sidecar put aside: no push for reader {reader}, the server refused this version"
            )),
        }
    }
}

fn finish(mut out: Vec<String>, manifest: &Manifest) -> Vec<String> {
    if manifest.status_url.is_some() {
        out.push("status report: would be POSTed".into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn fixture(tag: &str) -> (PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("kindled-plan-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("docs")).unwrap();
        let mut config = Config::defaults("http://h:1", &root, &root.join("docs"));
        config.thumbnail_dir = root.join("thumbs");
        config.clippings_path = root.join("clip.txt");
        (root, config)
    }

    fn manifest(json: serde_json::Value) -> Manifest {
        serde_json::from_value(json).unwrap()
    }

    fn items() -> serde_json::Value {
        serde_json::json!({
            "version": 4,
            "generated_at": 0,
            "items": [
                {"id": "a", "title": "A", "format": "azw3", "filename": "A.azw3", "size": 10,
                 "sha256": "aa", "url": "/a", "reading_state": {"mtime": 4000000000u64}},
                {"id": "b", "title": "B", "format": "azw3", "filename": "../B.azw3", "size": 10,
                 "sha256": "bb", "url": "/b"}
            ],
            "removals": [{"id": "r", "filename": "R.azw3", "ack_url": "/ack"}],
            "status_url": "/status"
        })
    }

    fn text(lines: &[String]) -> String {
        lines.join("\n")
    }

    #[test]
    fn the_plan_lists_each_item_and_removal_honouring_the_switches() {
        let (root, mut config) = fixture("switches");
        let m = manifest(items());
        let state = State::default();

        // Defaults: apply and removals are off.
        let out = text(&describe(&config, &m, &state, None, 0));
        assert!(out.contains("item a \"A\" -> A.azw3: download 10 bytes"), "{out}");
        assert!(out.contains("sidecar: SKIP sdr_apply_off"), "{out}");
        assert!(out.contains("item b \"B\" -> ../B.azw3: SKIP unsafe_path"), "{out}");
        assert!(out.contains("removal r \"R.azw3\": SKIP removals_off"), "{out}");
        assert!(out.contains("status report: would be POSTed"), "{out}");

        config.sdr_apply = true;
        config.removals = true;
        let out = text(&describe(&config, &m, &state, None, 0));
        assert!(out.contains("sidecar: apply server reading state"), "{out}");
        assert!(out.contains("removal r \"R.azw3\": remove"), "{out}");

        config.auto_download = false;
        let out = text(&describe(&config, &m, &state, None, 0));
        assert!(out.contains("item a \"A\" -> A.azw3: SKIP auto_download_off"), "{out}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn keep_and_replace_are_told_apart() {
        let (root, config) = fixture("keep");
        let path = root.join("docs/A.azw3");
        fs::write(&path, b"x").unwrap();
        let mut state = State::default();
        state.books.insert(
            "a".into(),
            BookState { path: path.clone(), sha256: "aa".into(), ..Default::default() },
        );
        let m = manifest(items());
        assert!(text(&describe(&config, &m, &state, None, 0)).contains("A.azw3: keep"));

        state.books.get_mut("a").unwrap().sha256 = "old".into();
        assert!(text(&describe(&config, &m, &state, None, 0)).contains("A.azw3: replace 10 bytes"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_plan_shows_phases_adoption_collisions_and_a_book_in_use() {
        let (root, config) = fixture("phases");
        let docs = root.join("docs");
        // "a" is on the device with the right bytes but no state: adopted.
        fs::write(docs.join("A.azw3"), b"0123456789").unwrap();
        let sha = crate::api::hash_file(&docs.join("A.azw3")).unwrap();
        let json = serde_json::json!({
            "version": 4,
            "items": [
                {"id": "a", "title": "A", "format": "azw3", "filename": "A.azw3", "size": 10,
                 "sha256": sha, "url": "/a"},
                {"id": "c", "title": "C", "format": "mobi", "filename": "A.mobi", "size": 10,
                 "sha256": "cc", "url": "/c"},
                {"id": "t", "title": "T", "format": "azw3", "filename": "T.azw3", "size": 10,
                 "sha256": "tt", "url": "/t"}
            ]
        });
        // "t" is tracked, outdated and its sidecar was just written: in use.
        fs::write(docs.join("T.azw3"), b"old").unwrap();
        fs::create_dir_all(docs.join("T.sdr")).unwrap();
        fs::write(docs.join("T.sdr/p"), b"x").unwrap();
        let mut state = State::default();
        state.books.insert(
            "t".into(),
            BookState { path: docs.join("T.azw3"), sha256: "old".into(), ..Default::default() },
        );

        let out = text(&describe(&config, &manifest(json), &state, None, 0));

        assert!(out.contains("phase 1:") && out.contains("phase 2:"), "{out}");
        assert!(out.contains("A.azw3: adopt the file already there"), "{out}");
        assert!(out.contains("A.mobi: SKIP filename_collision"), "{out}");
        assert!(out.contains("T.azw3: SKIP book_in_use"), "{out}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn pauses_and_frozen_modes_are_shown_and_plan_no_actions() {
        let (root, config) = fixture("modes");
        let mut json = items();
        json["paused"] = serde_json::json!(true);
        let out = text(&describe(&config, &manifest(json), &State::default(), None, 0));
        assert!(out.contains("mode: PAUSED by the server"), "{out}");
        assert!(!out.contains("download 10"), "{out}");

        fs::write(root.join("PAUSE"), b"").unwrap();
        let out = text(&describe(&config, &manifest(items()), &State::default(), None, 0));
        assert!(out.contains("local pause"), "{out}");
        assert!(!out.contains("-> A.azw3"), "{out}");
        fs::remove_file(root.join("PAUSE")).unwrap();

        let mut json = items();
        json["version"] = serde_json::json!(9);
        let out = text(&describe(&config, &manifest(json), &State::default(), None, 0));
        assert!(out.contains("mode: FROZEN"), "{out}");

        let state = State { firmware: Some("old".into()), ..Default::default() };
        let out = text(&describe(&config, &manifest(items()), &state, Some("new"), 0));
        assert!(out.contains("mode: FROZEN") && out.contains("accept-firmware"), "{out}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_plan_shows_clock_skew() {
        let (root, mut config) = fixture("skew");
        config.sdr_apply = true;
        let mut json = items();
        json["generated_at"] = serde_json::json!(1000);
        let out = text(&describe(&config, &manifest(json), &State::default(), None, 5000));
        assert!(out.contains("clock skew: 4000s"), "{out}");
        assert!(out.contains("sidecar: SKIP clock_skew"), "{out}");
        fs::remove_dir_all(&root).unwrap();
    }

    fn snapshot(dir: &Path) -> Vec<(PathBuf, u64)> {
        let mut found = vec![];
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let meta = entry.metadata().unwrap();
            found.push((entry.path(), meta.len()));
            if meta.is_dir() {
                found.extend(snapshot(&entry.path()));
            }
        }
        found.sort();
        found
    }

    #[test]
    fn the_plan_writes_nothing_and_spawns_nothing() {
        let (root, mut config) = fixture("readonly");
        config.lipc = true;
        config.removals = true;
        config.sdr_apply = true;
        config.thumbnails = true;
        fs::create_dir_all(&config.thumbnail_dir).unwrap();
        fs::write(&config.clippings_path, b"highlights").unwrap();
        config.vocabulary = true;
        config.vocabulary_path = root.join("vocab.db");
        fs::write(&config.vocabulary_path, b"words").unwrap();
        fs::write(root.join("docs/R.azw3"), b"book").unwrap();
        let mut json = items();
        json["clippings_url"] = serde_json::json!("/clippings");
        json["vocabulary_url"] = serde_json::json!("/vocabulary");
        json["items"][0]["thumbnail"] = serde_json::json!({"url": "/t", "filename": "t.jpg"});
        let before = snapshot(&root);
        let spawns = crate::lipc::SPAWNS.with(|n| n.get());

        let out = text(&describe(&config, &manifest(json), &State::default(), None, 0));

        assert!(out.contains("thumbnail: install"), "{out}");
        assert!(out.contains("clippings: upload"), "{out}");
        assert!(out.contains("vocabulary: upload"), "{out}");
        assert_eq!(snapshot(&root), before);
        assert_eq!(crate::lipc::SPAWNS.with(|n| n.get()), spawns);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_plan_follows_the_pass_for_covers_phase_one_and_low_space() {
        let (root, mut config) = fixture("follows");
        config.removals = true;
        config.thumbnails = true;
        fs::create_dir_all(&config.thumbnail_dir).unwrap();
        // A removal whose cover state never recorded: the pass leaves covers
        // alone, so the plan must not promise a thumbnail removal.
        fs::write(root.join("docs/R.azw3"), b"book").unwrap();
        let mut state = State::default();
        state.books.insert("r".into(), BookState { path: root.join("docs/R.azw3"), ..Default::default() });
        let json = serde_json::json!({
            "version": 4, "generated_at": 0, "items": [],
            "removals": [{"id": "r", "filename": "R.azw3", "thumbnail_filename": "c.jpg",
                          "ack_url": "/ack"}],
        });
        let out = text(&describe(&config, &manifest(json.clone()), &state, None, 0));
        assert!(out.contains("remove "), "{out}");
        assert!(!out.contains("+ thumbnail"), "{out}");
        state.books.get_mut("r").unwrap().thumbnail_filename = Some("c.jpg".into());
        let out = text(&describe(&config, &manifest(json), &state, None, 0));
        assert!(out.contains("+ thumbnail"), "{out}");

        // A partial that cannot be completed is dropped on low space.
        config.min_free_mb = u64::MAX / 2;
        fs::write(crate::api::partial_path(&root.join("docs/A.azw3")), b"half").unwrap();
        let json = serde_json::json!({
            "version": 4, "generated_at": 0, "items": [
                {"id": "a", "title": "A", "format": "azw3", "filename": "A.azw3", "size": 10,
                 "sha256": "aa", "url": "/a"}]
        });
        let out = text(&describe(&config, &manifest(json), &State::default(), None, 0));
        assert!(out.contains("would drop the partial"), "{out}");
        fs::remove_dir_all(&root).unwrap();
    }

    /// A sidecar directory holding one file whose mtime is `mtime`.
    fn sidecar(dir: &Path, mtime: u64) {
        fs::create_dir_all(dir).unwrap();
        let file = dir.join("position.mbp1");
        fs::write(&file, b"progress").unwrap();
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime);
        fs::File::options().write(true).open(&file).unwrap().set_modified(when).unwrap();
    }

    #[test]
    fn the_plan_names_the_reading_states_that_come_back_with_a_book() {
        let (root, mut config) = fixture("restore");
        let json = serde_json::json!({
            "version": 4, "generated_at": 0,
            "readers": [{"id": "1", "name": "Nicola"}, {"id": "2", "name": "Serena"}],
            "items": [{
                "id": "a", "title": "A", "format": "azw3", "filename": "A.azw3", "size": 10,
                "sha256": "aa", "url": "/a", "home": {"reader": "1"},
                "reading_state": {"mtime": 100},
                "reading_states": {"1": {"mtime": 100}, "2": {"mtime": 90}}
            }]
        });
        let lines = |config: &Config| {
            describe(config, &manifest(json.clone()), &State::default(), None, 0).join("\n")
        };
        let off = lines(&config);
        assert!(!off.contains("restore") && off.contains("  sidecar: SKIP sdr_apply_off"), "{off}");
        (config.home, config.lipc, config.positions, config.resume) = (true, true, true, true);
        let on = lines(&config);
        let live = "  sidecar: restore the server's reading state of reader 1 before the book is placed (mtime 100)";
        let aside = "  sidecar: restore the server's reading state of reader 2 and put it aside (mtime 90)";
        assert!(on.contains(live) && on.contains(aside), "{on}");
        assert!(!on.contains("SKIP sdr_apply_off"), "{on}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_plan_lists_the_push_of_every_reader_and_applies_only_the_holders_own_state() {
        let (root, mut config) = fixture("readers");
        config.sdr_apply = true;
        config.removals = true;
        let docs = root.join("docs");
        // Book "a": Serena (2) holds it, Nicola's (1) and Elmer's (3)
        // sidecars are put aside. Nicola's was pushed, Elmer's never.
        fs::write(docs.join("A.azw3"), b"x").unwrap();
        sidecar(&docs.join("A.sdr"), 1_000_300);
        let positions = positions::book_dir(&config, "a").unwrap();
        fs::create_dir_all(&positions).unwrap();
        let slot = positions.join(positions::SLOT_FILE);
        fs::write(&slot, r#"{"version":1,"holder":"2","first":"1","stems":{"1":"A","3":"A"}}"#)
            .unwrap();
        // She opened it from Folio Home an hour ago.
        let opened = |ago: u64| {
            let when = std::time::SystemTime::now() - std::time::Duration::from_secs(ago);
            fs::File::options().write(true).open(&slot).unwrap().set_modified(when).unwrap();
        };
        opened(3600);
        sidecar(&positions.join("1"), 1_000_100);
        sidecar(&positions.join("3"), 1_000_200);
        // Book "r", to be removed, with one sidecar put aside.
        fs::write(docs.join("R.azw3"), b"x").unwrap();
        sidecar(&positions::stash_dir(&config, "r", "1").unwrap(), 1_000_100);
        let mut state = State::default();
        // At the last pass Nicola held "a" and his sidecar was on the server.
        state.books.insert(
            "a".into(),
            BookState {
                path: docs.join("A.azw3"),
                sha256: "aa".into(),
                pushed_sdr_mtime: 1_000_100,
                live_reader: Some("1".into()),
                ..Default::default()
            },
        );
        let json = serde_json::json!({
            "version": 4, "generated_at": 0,
            "items": [
                {"id": "a", "title": "A", "format": "azw3", "filename": "A.azw3", "size": 10,
                 "sha256": "aa", "url": "/a",
                 "reading_state": {"mtime": 4000000000u64},
                 "reading_states": {"1": {"mtime": 4000000001u64}, "2": {"mtime": 4000000002u64}}}
            ],
            "removals": [{"id": "r", "filename": "R.azw3", "ack_url": "/ack"}],
        });
        let before = fs::read_dir(&positions).unwrap().count();

        let out = text(&describe(&config, &manifest(json.clone()), &state, None, 0));
        assert!(out.contains("  sidecar: push local reading state of reader 2 (mtime 1000300)"), "{out}");
        assert!(out.contains("  sidecar put aside: push reading state of reader 3 (mtime 1000200)"), "{out}");
        assert!(!out.contains("reader 1 (mtime 1000100)"), "Nicola's is on the server: {out}");
        // Her own state from the server, not the owner's unnamed one.
        assert!(out.contains("  sidecar: apply server reading state of reader 2 (mtime 4000000002)"), "{out}");
        assert!(!out.contains("mtime 4000000000"), "{out}");
        assert!(
            out.contains("R.azw3 + sidecar + 1 sidecar(s) put aside (push newer reading state first), then ack"),
            "{out}"
        );
        // Read-only: the marks moved in a copy, nothing was written.
        assert_eq!(state.books["a"].live_reader.as_deref(), Some("1"));
        assert_eq!(fs::read_dir(&positions).unwrap().count(), before);

        // A book Folio Home opened a moment ago is in use: its pushes go
        // on, nothing is applied onto it.
        opened(5);
        let out = text(&describe(&config, &manifest(json.clone()), &state, None, 0));
        assert!(out.contains("  sidecar: push local reading state of reader 2 (mtime 1000300)"), "{out}");
        assert!(out.contains("  sidecar: SKIP book_in_use"), "{out}");
        assert!(!out.contains("sidecar: apply"), "{out}");

        // An unfinished swap is named, not guessed around.
        fs::write(
            positions.join(positions::SLOT_FILE),
            r#"{"version":1,"holder":"2","swap":{"from":"2","to":"1"}}"#,
        )
        .unwrap();
        let json = serde_json::json!({
            "version": 4, "generated_at": 0,
            "items": [{"id": "a", "title": "A", "format": "azw3", "filename": "A.azw3", "size": 10,
                       "sha256": "aa", "url": "/a"}],
        });
        let out = text(&describe(&config, &manifest(json), &state, None, 0));
        assert!(out.contains("reader positions of this book are unsettled"), "{out}");
        assert!(!out.contains("sidecar: push"), "{out}");
        fs::remove_dir_all(&root).unwrap();
    }
}
