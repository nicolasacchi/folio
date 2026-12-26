//! The words looked up on the Kindle (`VOCABULARY=1`). The firmware keeps them,
//! each with its sentence and its book, in a SQLite file of its own. kindled
//! does not look inside: Folio takes the file whole, reads it and forgets it.
//! It is only ever read here.
//!
//! The Kindle does not know who looked a word up. Folio tells that from the
//! reading states, so the file goes after the sidecars of the same pass.

use std::fs;
use std::io;
use std::path::Path;

use crate::api::{ApiError, Client};
use crate::config::Config;
use crate::state::State;
use crate::sync;

/// Folio takes no more.
const MAX_BYTES: u64 = 10 * 1024 * 1024;

/// What a pass does with the file. Shared with the dry-run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// No file, or this one was sent, refused or found unfit before.
    Nothing,
    /// The Kindle is writing it: the next pass looks again.
    Busy,
    /// Empty, or over the cap.
    Unfit { mtime: u64, bytes: u64 },
    Send { mtime: u64, bytes: u64 },
}

pub fn plan(config: &Config, state: &State) -> Plan {
    let Ok(meta) = fs::metadata(&config.vocabulary_path) else {
        return Plan::Nothing; // no word looked up yet
    };
    let (mtime, bytes) = (sync::mtime_secs(&meta), meta.len());
    if mtime <= state.vocabulary_pushed_mtime.max(state.vocabulary_rejected_mtime) {
        Plan::Nothing
    } else if being_written(&config.vocabulary_path) {
        Plan::Busy
    } else if fits(bytes) {
        Plan::Send { mtime, bytes }
    } else {
        Plan::Unfit { mtime, bytes }
    }
}

fn fits(bytes: u64) -> bool {
    (1..=MAX_BYTES).contains(&bytes)
}

/// While SQLite changes a file, what is not in it yet (or what is to be put
/// back) lies in one of these beside it. Both can stay behind empty.
fn being_written(path: &Path) -> bool {
    ["-journal", "-wal"].iter().any(|suffix| {
        let mut beside = path.as_os_str().to_os_string();
        beside.push(suffix);
        fs::metadata(beside).is_ok_and(|meta| meta.len() > 0)
    })
}

/// Sends the file when there is news in it. A refusal is about these bytes and
/// not about the pass: it is logged, noted, and no error.
pub fn push(config: &Config, client: &Client, state: &mut State, url: &str) -> Result<(), ApiError> {
    let planned = plan(config, state);
    let mtime = match planned {
        Plan::Nothing | Plan::Busy => return Ok(()),
        Plan::Unfit { mtime, bytes } => {
            logln!("vocabulary: {bytes} bytes, not sent until it changes (1 to {MAX_BYTES} are)");
            state.vocabulary_rejected_mtime = mtime;
            return Ok(());
        }
        Plan::Send { mtime, .. } => mtime,
    };
    let body = fs::read(&config.vocabulary_path)?;
    // The Kindle takes no notice of us: a word looked up meanwhile can leave
    // half of the old file and half of the new one in `body`.
    if plan(config, state) != planned {
        logln!("vocabulary: changed while it was being read; the next pass sends it");
        return Ok(());
    }
    match client.put_vocabulary(url, body) {
        Ok(answer) => {
            logln!("vocabulary: sent; {} new, {} waiting for a reader", answer.new, answer.waiting);
            state.vocabulary_pushed_mtime = mtime;
            Ok(())
        }
        Err(ApiError::Status(code, _)) if (400..500).contains(&code) && code != 429 => {
            logln!("vocabulary: refused by Folio ({code}); not sent again until it changes");
            state.vocabulary_rejected_mtime = mtime;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// What `doctor` says of it, and whether that is a warning.
pub fn text(config: &Config) -> (bool, String) {
    if !config.vocabulary {
        return (false, "off (VOCABULARY=0)".into());
    }
    let path = config.vocabulary_path.display();
    let bytes = match fs::File::open(&config.vocabulary_path).and_then(|file| file.metadata()) {
        Ok(meta) => meta.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (false, format!("on; {path} absent (no word looked up yet)"));
        }
        Err(error) => return (true, format!("on, but {path} cannot be read ({error})")),
    };
    if !fits(bytes) {
        (true, format!("on, but {path} has {bytes} bytes: only 1 to {MAX_BYTES} are sent"))
    } else if being_written(&config.vocabulary_path) {
        (false, format!("on; {path} is being written (a -journal or -wal beside it), sent after that"))
    } else {
        (false, format!("on; {path} readable, {bytes} bytes"))
    }
}
