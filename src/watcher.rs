//! Keeping the index current: one-shot sync, and the watch loop used by `mds watch`
//! and by the MCP server.

use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::Result;
use notify_debouncer_full::{new_debouncer, notify::RecursiveMode, DebounceEventResult};
use tantivy::{IndexReader, IndexWriter, Searcher};

use crate::links;
use crate::store::{Store, SyncStats};

/// Full sync + commit with a writer the caller already holds.
pub fn sync_once(st: &Store, w: IndexWriter) -> Result<SyncStats> {
    let reader = st.reader()?;
    let mut slot = Some(w);
    let stats = commit_with_retry(st, &mut slot, &reader, |w, s| st.sync(w, s))?;
    if let (true, Some(w)) = (stats.changed() > 0, slot) {
        // Short-lived process: let pending segment merges finish before exiting.
        let t = std::time::Instant::now();
        w.wait_merging_threads()?;
        log::debug!("merge wait {:.2?}", t.elapsed());
    }
    Ok(stats)
}

/// What `search` (and friends) do before reading, so that they stay fast while
/// notes change underneath:
/// * another process holds the writer (`mds watch`, a background index): it keeps the
///   index fresh; read the current snapshot right away.
/// * a few files changed: index them inline (~0.1s).
/// * many changed (e.g. after `git pull`): start `mds index` in the background at low
///   priority and answer from the current snapshot now. Returns the backlog size so the
///   caller can say the results may lag.
pub fn refresh(st: &Store) -> Result<usize> {
    let Some(w) = st.try_writer()? else { return Ok(0) };
    if git_busy(st) {
        // mid-pull: files may be missing for a moment; answer from the snapshot and
        // let the next search (or the watcher) pick up the finished state
        return Ok(0);
    }
    let reader = st.reader()?;
    let pending = st.pending(&reader.searcher())?;
    if pending == 0 {
        return Ok(0);
    }
    if pending <= crate::store::INLINE_SYNC_MAX {
        sync_once(st, w)?;
        return Ok(0);
    }
    drop(w); // release the lock for the background indexer
    spawn_background_index(st)?;
    Ok(pending)
}

/// `mds -r <root> index` as a detached, below-normal-priority process.
pub fn spawn_background_index(st: &Store) -> Result<()> {
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.arg("-r")
        .arg(&st.root)
        .arg("index")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    cmd.spawn()?;
    Ok(())
}

/// Run one batch + commit. If writing fails (on Windows, antivirus or indexers can
/// briefly deny access to a freshly created segment file), drop the writer, take a new
/// one and redo the batch. Safe because the index only changes on a successful commit
/// and sync is idempotent.
pub fn commit_with_retry(
    st: &Store,
    slot: &mut Option<IndexWriter>,
    reader: &IndexReader,
    op: impl Fn(&IndexWriter, &Searcher) -> Result<SyncStats>,
) -> Result<SyncStats> {
    const ATTEMPTS: u32 = 4;
    for attempt in 1..=ATTEMPTS {
        if slot.is_none() {
            *slot = Some(st.writer()?);
        }
        let w = slot.as_mut().expect("writer present");
        let res = op(w, &reader.searcher()).and_then(|s| {
            if s.changed() > 0 {
                let t = std::time::Instant::now();
                w.commit()?;
                log::debug!("commit {:.2?}", t.elapsed());
            }
            Ok(s)
        });
        match res {
            Ok(s) => {
                if s.changed() > 0 {
                    reader.reload()?;
                }
                return Ok(s);
            }
            Err(e) => {
                // add_document only reports "writer was killed"; joining the dead
                // workers via commit yields the actual cause.
                let e = if format!("{e}").contains("killed") {
                    w.commit().err().map(anyhow::Error::from).unwrap_or(e)
                } else {
                    e
                };
                *slot = None; // drops the writer and its lock; uncommitted work is discarded
                if attempt == ATTEMPTS {
                    return Err(e);
                }
                log::warn!("index write failed (attempt {attempt}/{ATTEMPTS}), retrying: {e:#}");
                std::thread::sleep(Duration::from_millis(250 * attempt as u64));
            }
        }
    }
    unreachable!()
}

/// Initial sync, then follow file-system events until the process ends.
/// Holds the writer lock for its whole life.
pub fn watch(st: &Store, w: IndexWriter, debounce: Duration) -> Result<()> {
    let mut slot = Some(w);
    let reader = st.reader()?;
    let t = Instant::now();
    let stats = commit_with_retry(st, &mut slot, &reader, |w, s| st.sync(w, s))?;
    log::info!(
        "initial sync: +{} ~{} -{} ({:.2?}); {} notes. watching {}",
        stats.added, stats.updated, stats.removed, t.elapsed(),
        st.note_count(&reader.searcher()).unwrap_or(0), st.root.display()
    );

    let (tx, rx) = mpsc::channel::<DebounceEventResult>();
    let mut debouncer = new_debouncer(debounce, None, tx)?;
    debouncer.watch(&st.root, RecursiveMode::Recursive)?;

    // Safety net for missed events (watch buffer overflow, network drives, a file
    // that was locked while git wrote it): a periodic full sync. With nothing
    // changed it only walks the tree and reads fast fields (~0.07s for 30k notes).
    const RESCAN: Duration = Duration::from_secs(30);
    const RETRY: Duration = Duration::from_secs(1);
    let mut wait = if stats.deferred > 0 { RETRY } else { RESCAN };
    loop {
        let mut batch = Vec::new();
        let mut full = false;
        match rx.recv_timeout(wait) {
            Ok(first) => batch.push(first),
            Err(RecvTimeoutError::Timeout) => full = true,
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // Batch everything already queued into one commit.
        while let Ok(more) = rx.try_recv() {
            batch.push(more);
        }
        let mut paths: Vec<String> = Vec::new();
        for res in batch {
            match res {
                Ok(events) => {
                    for ev in events {
                        for p in &ev.paths {
                            classify(st, p, &mut paths, &mut full);
                        }
                    }
                }
                Err(errs) => {
                    for e in errs {
                        log::warn!("watch error: {e}");
                    }
                    full = true; // events may have been lost (e.g. buffer overflow)
                }
            }
        }
        paths.sort();
        paths.dedup();
        // Mass change (git checkout, bulk rename): one fast-field resync beats
        // per-path lookups.
        if paths.len() > 200 {
            full = true;
        }
        if paths.is_empty() && !full {
            continue;
        }

        // git rewrites files by delete + create; indexing mid-checkout would drop
        // notes for a moment. Wait until git releases its lock, then sync once.
        if git_busy(st) {
            let t = Instant::now();
            while git_busy(st) && t.elapsed() < Duration::from_secs(120) {
                std::thread::sleep(Duration::from_millis(200));
                while rx.try_recv().is_ok() {} // the resync below covers these
            }
            full = true;
        }

        let t = Instant::now();
        let res = commit_with_retry(st, &mut slot, &reader, |w, s| {
            if full { st.sync(w, s) } else { st.update_paths(w, s, &paths) }
        });
        wait = match &res {
            Ok(s) if s.deferred > 0 => {
                log::info!("{} file(s) busy, retrying in {:?}", s.deferred, RETRY);
                // retry with a full (cheap) sync: the busy paths are not remembered
                RETRY
            }
            _ => RESCAN,
        };
        match res {
            Ok(s) if s.changed() > 0 => log::info!(
                "{} +{} ~{} -{} ({:.2?}){}",
                if full { "resync" } else { "update" },
                s.added, s.updated, s.removed, t.elapsed(),
                if full || paths.len() > 5 { String::new() } else { format!(" {}", paths.join(", ")) }
            ),
            Ok(_) => {}
            // keep watching; the next event or a restart resyncs everything
            Err(e) => log::error!("index error, batch skipped: {e:#}"),
        }
    }
    Ok(())
}

/// A git command is rewriting the working tree (pull, checkout, merge, rebase).
pub fn git_busy(st: &Store) -> bool {
    st.root.join(".git").join("index.lock").exists()
}

/// Markdown file → targeted update. Directory, folder rename or unknown vanished
/// path → full (mtime-based, cheap) resync so nothing under it is missed.
fn classify(st: &Store, p: &Path, paths: &mut Vec<String>, full: &mut bool) {
    let Some(rel) = st.rel(p) else { return };
    if rel.split('/').any(|c| c.starts_with('.')) {
        return; // .md-search itself, .git, .obsidian, editor temp files
    }
    if links::is_markdown(&rel) {
        paths.push(rel);
    } else if p.is_dir() || !p.exists() && Path::new(&rel).extension().is_none() {
        *full = true;
    }
}
