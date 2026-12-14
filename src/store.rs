//! Tantivy-backed store.
//!
//! Two kinds of index documents:
//! * `doc` — one per markdown file: title, tags, link keys, idents, file mtime/size/hash.
//!   This is the unit of change detection and of the link graph.
//! * `sec` — one per section chunk (see `parser::Section`): the original markdown of a
//!   heading section. This is the unit of retrieval: a question returns the sections
//!   that answer it, not whole files.
//!
//! The index is the single source of truth for what is indexed (file mtime/size/hash
//! live in fast fields of the `doc` records). No side manifest can drift; an
//! interrupted run is repaired by the next sync.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use anyhow::{bail, Context, Result};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::WalkState;
use rayon::prelude::*;
use serde::Serialize;
use tantivy::collector::{Count, DocSetCollector, TopDocs};
use tantivy::indexer::UserOperation;
use tantivy::query::{
    BooleanQuery, BoostQuery, Occur, PhraseQuery, Query, QueryParser, RegexQuery, TermQuery,
};
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value, FAST, INDEXED, STORED,
    STRING,
};
use tantivy::snippet::SnippetGenerator;
use tantivy::tokenizer::TextAnalyzer;
use tantivy::{
    DocAddress, DocSet, Index, IndexReader, IndexWriter, ReloadPolicy, Searcher, TantivyDocument,
    Term, TERMINATED,
};

use crate::directory::NoSyncDirectory;

use crate::links;
use crate::parser::{self, Link};
use crate::tokenizer::{self, MixedCjkTokenizer};

/// Bump when the schema or the meaning of a field changes; the index is rebuilt.
const SCHEMA_VERSION: &str = "3";
/// Change-detection backlog above which `search` hands indexing to a background
/// process instead of making the user wait (a few dozen files index in ~0.1s).
pub const INLINE_SYNC_MAX: usize = 64;
/// Indexing buffer shared by tantivy's indexing threads. Bigger = fewer, larger
/// segments on bulk indexing (less merge work later).
const WRITER_HEAP: usize = 256 * 1024 * 1024;
/// Tantivy needs >= 15MB of the heap per indexing thread.
const MIN_HEAP_PER_THREAD: usize = 32 * 1024 * 1024;
/// Files larger than this are skipped (generated dumps would dominate the index).
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const KIND_DOC: &str = "doc";
const KIND_SEC: &str = "sec";

/// Query words that carry no topic in a natural-language question. BM25's IDF already
/// down-weights frequent words; this only drops the ones that are pure question form.
const STOP_TERMS: &[&str] = &[
    // ko (bigrams as produced by the tokenizer)
    "어떻", "떻게", "무엇", "엇인", "인가", "인지", "나요", "까요", "해줘", "려줘", "알려", "뭐야",
    "뭐지", "있어", "있나", "는지", "을까", "할까", "하면", "되나", "되는", "어떤", "관련", "대해",
    // en
    "a", "an", "the", "is", "are", "was", "were", "be", "what", "how", "why", "when", "where",
    "which", "who", "do", "does", "did", "to", "of", "in", "on", "for", "and", "or", "with",
    "can", "could", "should", "would", "i", "you", "it", "this", "that", "me", "my", "about",
];

#[derive(Clone, Copy)]
pub struct Fields {
    pub key: Field,
    /// xxh3 of the file path, on every record of a file: numeric file identity for
    /// change detection and deletion (no string dictionary lookups).
    pub pid: Field,
    pub doc: Field,
    pub kind: Field,
    pub title: Field,
    pub heading: Field,
    pub body: Field,
    pub tags: Field,
    pub ident: Field,
    pub links: Field,
    pub links_json: Field,
    pub line: Field,
    pub mtime: Field,
    pub size: Field,
    pub hash: Field,
}

fn build_schema() -> Schema {
    let text = || {
        let idx = TextFieldIndexing::default()
            .set_tokenizer(tokenizer::NAME)
            .set_index_option(IndexRecordOption::WithFreqsAndPositions);
        TextOptions::default().set_indexing_options(idx).set_stored()
    };
    let mut b = Schema::builder();
    b.add_text_field("key", STRING | STORED | FAST); // unique: "rel" or "rel§n"
    b.add_u64_field("pid", INDEXED | FAST);
    b.add_text_field("doc", STRING | STORED | FAST); // owning file: "rel"
    b.add_text_field("kind", STRING | FAST);
    b.add_text_field("title", text());
    b.add_text_field("heading", text());
    b.add_text_field("body", text());
    b.add_text_field("tags", STRING | STORED);
    b.add_text_field("ident", STRING | STORED);
    b.add_text_field("links", STRING);
    b.add_text_field("links_json", STORED);
    b.add_u64_field("line", STORED);
    // FAST (columnar): sync reads these for every file without touching the doc store.
    b.add_u64_field("mtime", STORED | FAST);
    b.add_u64_field("size", STORED | FAST);
    b.add_u64_field("hash", STORED | FAST);
    b.build()
}

pub struct Store {
    pub root: PathBuf,
    /// Where the index and logs live (outside the notes).
    pub data: PathBuf,
    pub index: Index,
    pub f: Fields,
    ignore: Gitignore,
}

struct DiskFile {
    rel: String,
    abs: PathBuf,
    stat: Option<(u64, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct FileMeta {
    mtime: u64,
    size: u64,
    hash: u64,
}

#[derive(Debug, Default)]
pub struct SyncStats {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub unchanged: usize,
    /// Files that changed but could not be read (being written); retry soon.
    pub deferred: usize,
}

impl SyncStats {
    pub fn changed(&self) -> usize {
        self.added + self.updated + self.removed
    }
}

enum Change {
    Added,
    Updated,
}

enum Prep {
    Unchanged,
    /// Changed but unreadable right now.
    Deferred,
    /// Indexed before, now excluded (too large): remove.
    Drop,
    Replace(Vec<TantivyDocument>, Change),
}

#[derive(Debug, Clone, Serialize)]
pub struct DocRef {
    pub path: String,
    pub title: String,
}

#[derive(Debug, Serialize)]
pub struct Hit {
    pub path: String,
    pub title: String,
    /// Heading path of the section ("" = before the first heading).
    pub heading: String,
    pub line: u64,
    pub score: f32,
    /// With several queries: which ones (1-based) found this section.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub matched_queries: Vec<usize>,
    pub tags: Vec<String>,
    /// Original markdown of the section.
    pub text: String,
    /// Documents this note links to (resolved).
    pub links_to: Vec<DocRef>,
    pub backlinks: usize,
}

#[derive(Debug, Serialize)]
pub struct ResolvedLink {
    pub link: Link,
    /// Matching documents; empty = broken, >1 = ambiguous name.
    pub targets: Vec<DocRef>,
}

#[derive(Debug, Serialize)]
pub struct Backlink {
    pub source: String,
    pub source_title: String,
    pub link: Link,
}

fn open_index(dir: &Path) -> Result<Index> {
    let d = NoSyncDirectory::open(dir)?;
    let index = if dir.join("meta.json").exists() {
        Index::open(d)?
    } else {
        Index::create(d, build_schema(), tantivy::IndexSettings::default())?
    };
    index
        .tokenizers()
        .register(tokenizer::NAME, TextAnalyzer::builder(MixedCjkTokenizer).build());
    // Touch every segment once so a damaged one is caught here, not mid-search.
    let reader: IndexReader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into()?;
    for seg in reader.searcher().segment_readers() {
        seg.fast_fields().u64("pid")?;
    }
    Ok(index)
}

pub fn path_id(rel: &str) -> u64 {
    xxhash_rust::xxh3::xxh3_64(rel.as_bytes())
}

/// Indexing threads. Each thread writes its own segment per commit; 8+ segments
/// trigger merges that a short-lived process then has to wait for. Indexing is
/// bound by reading files (measured: 30k notes, 16 cores: 4 threads 4.4s, 8 threads
/// 5.9s, 16 threads 5.2s), so a few threads suffice. Override with MDS_THREADS.
fn writer_threads() -> usize {
    let max = WRITER_HEAP / MIN_HEAP_PER_THREAD;
    if let Some(n) = std::env::var("MDS_THREADS").ok().and_then(|v| v.parse::<usize>().ok()) {
        return n.clamp(1, max);
    }
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    cores.clamp(1, 4)
}

pub fn modified_nanos(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

impl Store {
    /// Index data lives outside the notes: `%LOCALAPPDATA%\md-search\<name>-<hash>`.
    /// Keeps git working trees clean (`git clean -fdx` cannot wipe it), produces no
    /// watch events inside the notes, and is never picked up by sync tools.
    pub fn data_dir(root: &Path) -> Result<PathBuf> {
        let base = std::env::var_os("MDS_DATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .context("cannot locate a data directory (set MDS_DATA)")?;
        let key = root.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
        let name: String = root
            .file_name()
            .map(|n| n.to_string_lossy().chars().filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_').collect())
            .unwrap_or_default();
        Ok(base.join("md-search").join(format!("{}-{:016x}", name, xxhash_rust::xxh3::xxh3_64(key.as_bytes()))))
    }

    pub fn open(root: &Path, rebuild: bool) -> Result<Store> {
        let root = std::path::absolute(root)?;
        if !root.is_dir() {
            bail!("notes folder not found: {}", root.display());
        }
        let data = Self::data_dir(&root)?;
        let dir = data.join("index");
        let version_file = data.join("VERSION");
        let stale = fs::read_to_string(&version_file)
            .map(|v| v.trim() != SCHEMA_VERSION)
            .unwrap_or(true);
        if (rebuild || stale) && dir.exists() {
            fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
        }
        fs::create_dir_all(&dir)?;
        fs::write(&version_file, SCHEMA_VERSION)?;
        fs::write(data.join("ROOT"), root.to_string_lossy().as_bytes())?;

        let index = match open_index(&dir) {
            Ok(i) => i,
            Err(e) => {
                // The index is a rebuildable cache (and writes skip fsync): if it is
                // damaged, start over instead of failing.
                log::warn!("index unreadable ({e:#}); rebuilding");
                fs::remove_dir_all(&dir)?;
                fs::create_dir_all(&dir)?;
                open_index(&dir)?
            }
        };
        let s = index.schema();
        let g = |n: &str| s.get_field(n).with_context(|| format!("schema missing field {n}"));
        let f = Fields {
            key: g("key")?,
            pid: g("pid")?,
            doc: g("doc")?,
            kind: g("kind")?,
            title: g("title")?,
            heading: g("heading")?,
            body: g("body")?,
            tags: g("tags")?,
            ident: g("ident")?,
            links: g("links")?,
            links_json: g("links_json")?,
            line: g("line")?,
            mtime: g("mtime")?,
            size: g("size")?,
            hash: g("hash")?,
        };

        let mut gb = GitignoreBuilder::new(&root);
        for name in [".gitignore", ".ignore", ".mdsignore"] {
            let p = root.join(name);
            if p.exists() {
                gb.add(p);
            }
        }
        let ignore = gb.build().unwrap_or_else(|_| Gitignore::empty());

        Ok(Store { root, data, index, f, ignore })
    }

    /// Fails fast if another process (e.g. `mds watch` / `mds mcp`) holds the lock.
    pub fn writer(&self) -> Result<IndexWriter> {
        self.index.writer_with_num_threads(writer_threads(), WRITER_HEAP).map_err(|e| match e {
            tantivy::TantivyError::LockFailure(..) => {
                anyhow::anyhow!("index is locked by another writer (is `mds watch` or `mds mcp` running?)")
            }
            e => e.into(),
        })
    }

    /// Like `writer`, but returns None when locked instead of failing.
    pub fn try_writer(&self) -> Result<Option<IndexWriter>> {
        match self.index.writer_with_num_threads(writer_threads(), WRITER_HEAP) {
            Ok(w) => Ok(Some(w)),
            Err(tantivy::TantivyError::LockFailure(..)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn reader(&self) -> Result<IndexReader> {
        Ok(self.index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into()?)
    }

    // ---------- paths ----------

    pub fn rel(&self, abs: &Path) -> Option<String> {
        let r = abs.strip_prefix(&self.root).ok()?;
        let s: Vec<String> = r
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        if s.is_empty() { None } else { Some(s.join("/")) }
    }

    /// Same rules as the full walk: markdown, no hidden components, not ignored.
    pub fn is_included(&self, rel: &str) -> bool {
        links::is_markdown(rel)
            && !rel.split('/').any(|c| c.starts_with('.'))
            && !self
                .ignore
                .matched_path_or_any_parents(self.root.join(rel), false)
                .is_ignore()
    }

    /// Parallel walk. mtime/size come from the directory listing, so unchanged files
    /// cost no extra syscall.
    fn scan_disk(&self) -> Vec<DiskFile> {
        let out = Mutex::new(Vec::new());
        ignore::WalkBuilder::new(&self.root)
            .hidden(true)
            .add_custom_ignore_filename(".mdsignore")
            .require_git(false)
            // only ignore files inside the notes folder: a .gitignore in some parent
            // directory, or the user's global git excludes, must not hide notes
            .parents(false)
            .git_global(false)
            .build_parallel()
            .run(|| {
                let out = &out;
                Box::new(move |e| {
                    let Ok(e) = e else { return WalkState::Continue };
                    if !e.file_type().is_some_and(|t| t.is_file()) {
                        return WalkState::Continue;
                    }
                    let Some(rel) = self.rel(e.path()) else { return WalkState::Continue };
                    if !links::is_markdown(&rel) {
                        return WalkState::Continue;
                    }
                    let stat = e.metadata().ok().map(|m| (modified_nanos(&m), m.len()));
                    out.lock().unwrap().push(DiskFile { rel, abs: e.into_path(), stat });
                    WalkState::Continue
                })
            });
        out.into_inner().unwrap()
    }

    fn file_meta(&self, searcher: &Searcher, addr: DocAddress) -> Result<FileMeta> {
        let ff = searcher.segment_reader(addr.segment_ord).fast_fields();
        let get = |n: &str| -> Result<u64> { Ok(ff.u64(n)?.first(addr.doc_id).unwrap_or(0)) };
        Ok(FileMeta { mtime: get("mtime")?, size: get("size")?, hash: get("hash")? })
    }

    /// path id -> meta for every indexed file. Walks the posting list of `kind:doc`
    /// per segment and reads numeric fast fields only: no doc store, no strings.
    fn indexed(&self, searcher: &Searcher) -> Result<HashMap<u64, FileMeta>> {
        let mut out = HashMap::new();
        let term = Term::from_field_text(self.f.kind, KIND_DOC);
        for seg in searcher.segment_readers() {
            let inv = seg.inverted_index(self.f.kind)?;
            let Some(mut postings) = inv.read_postings(&term, IndexRecordOption::Basic)? else { continue };
            let ff = seg.fast_fields();
            let (pid, mt, sz, hs) = (ff.u64("pid")?, ff.u64("mtime")?, ff.u64("size")?, ff.u64("hash")?);
            let alive = seg.alive_bitset();
            let mut doc = postings.doc();
            while doc != TERMINATED {
                if alive.is_none_or(|a| a.is_alive(doc)) {
                    if let Some(p) = pid.first(doc) {
                        out.insert(
                            p,
                            FileMeta {
                                mtime: mt.first(doc).unwrap_or(0),
                                size: sz.first(doc).unwrap_or(0),
                                hash: hs.first(doc).unwrap_or(0),
                            },
                        );
                    }
                }
                doc = postings.advance();
            }
        }
        Ok(out)
    }

    // ---------- writing ----------

    fn delete_file_op(&self, pid: u64) -> UserOperation {
        UserOperation::Delete(Term::from_field_u64(self.f.pid, pid))
    }

    /// The `doc` record plus one record per section.
    fn build_docs(&self, rel: &str, content: &str, meta: FileMeta) -> Result<Vec<TantivyDocument>> {
        let p = parser::parse(rel, content);
        let f = &self.f;
        let mut out = Vec::with_capacity(p.sections.len() + 1);

        let mut d = TantivyDocument::default();
        let pid = path_id(rel);
        d.add_text(f.key, rel);
        d.add_u64(f.pid, pid);
        d.add_text(f.doc, rel);
        d.add_text(f.kind, KIND_DOC);
        d.add_text(f.title, &p.title);
        for a in &p.aliases {
            d.add_text(f.title, a);
        }
        for t in &p.tags {
            d.add_text(f.tags, t);
        }
        for i in links::idents(rel, p.id.as_deref(), &p.aliases) {
            d.add_text(f.ident, i);
        }
        let keys: HashSet<&str> = p.links.iter().map(|l| l.key.as_str()).collect();
        for k in keys {
            d.add_text(f.links, k);
        }
        d.add_text(f.links_json, serde_json::to_string(&p.links)?);
        d.add_u64(f.mtime, meta.mtime);
        d.add_u64(f.size, meta.size);
        d.add_u64(f.hash, meta.hash);
        out.push(d);

        for (i, s) in p.sections.iter().enumerate() {
            let mut d = TantivyDocument::default();
            d.add_text(f.key, format!("{rel}§{i}"));
            d.add_u64(f.pid, pid);
            d.add_text(f.doc, rel);
            d.add_text(f.kind, KIND_SEC);
            // title on every section so a question naming the note ranks all its parts
            d.add_text(f.title, &p.title);
            for a in &p.aliases {
                d.add_text(f.title, a);
            }
            d.add_text(f.heading, &s.heading);
            d.add_text(f.body, &s.text);
            for t in &p.tags {
                d.add_text(f.tags, t);
            }
            d.add_u64(f.line, s.line as u64);
            out.push(d);
        }
        Ok(out)
    }

    /// Read + parse one file if it changed. Pure (no writer), so it runs in parallel.
    fn prepare(&self, rel: &str, abs: &Path, old: Option<&FileMeta>) -> Prep {
        let meta = match fs::metadata(abs) {
            Ok(m) => m,
            Err(_) => return Prep::Unchanged, // vanished mid-sync; the next sync removes it
        };
        let (mtime, size) = (modified_nanos(&meta), meta.len());
        if old.is_some_and(|o| o.mtime == mtime && o.size == size) {
            return Prep::Unchanged;
        }
        if size > MAX_FILE_BYTES {
            return if old.is_some() { Prep::Drop } else { Prep::Unchanged };
        }
        let bytes = match fs::read(abs) {
            Ok(b) => b,
            // e.g. git or an editor is writing it right now; retry shortly
            Err(_) => return Prep::Deferred,
        };
        // Same content with a new mtime (git checkout, touch) is re-indexed too: that
        // stores the new mtime, otherwise every later sync would read the file again.
        let hash = xxhash_rust::xxh3::xxh3_64(&bytes);
        let content = String::from_utf8_lossy(&bytes);
        match self.build_docs(rel, &content, FileMeta { mtime, size, hash }) {
            Ok(docs) => Prep::Replace(docs, if old.is_some() { Change::Updated } else { Change::Added }),
            Err(e) => {
                log::warn!("{rel}: {e:#}");
                Prep::Deferred
            }
        }
    }

    /// Parse `items` in parallel, then replace their records in the index.
    fn apply(
        &self,
        w: &IndexWriter,
        items: Vec<(String, PathBuf, Option<FileMeta>)>,
        st: &mut SyncStats,
    ) -> Result<()> {
        // chunked so tens of thousands of parsed files are never all in memory at once
        let (mut t_parse, mut t_send) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
        for chunk in items.chunks(1024) {
            let t0 = std::time::Instant::now();
            let prepared: Vec<_> = chunk
                .par_iter()
                .map(|(rel, abs, old)| (rel, self.prepare(rel, abs, old.as_ref())))
                .collect();
            // One grouped batch per chunk instead of interleaved single ops.
            let mut ops = Vec::new();
            for (rel, p) in prepared {
                let (docs, ch) = match p {
                    Prep::Unchanged => {
                        st.unchanged += 1;
                        continue;
                    }
                    Prep::Deferred => {
                        st.deferred += 1;
                        continue;
                    }
                    Prep::Drop => {
                        ops.push(self.delete_file_op(path_id(rel)));
                        st.removed += 1;
                        continue;
                    }
                    Prep::Replace(docs, ch) => (docs, ch),
                };
                match ch {
                    // a new file has nothing to delete; deletes are not free
                    Change::Added => st.added += 1,
                    Change::Updated => {
                        ops.push(self.delete_file_op(path_id(rel)));
                        st.updated += 1;
                    }
                }
                ops.extend(docs.into_iter().map(UserOperation::Add));
            }
            t_parse += t0.elapsed();
            let t1 = std::time::Instant::now();
            if !ops.is_empty() {
                w.run(ops)?;
            }
            t_send += t1.elapsed();
        }
        log::debug!("apply: {} files, read+parse {:.2?}, hand-off to indexer {:.2?}", items.len(), t_parse, t_send);
        Ok(())
    }

    /// Number of files that differ between disk and index (by mtime/size), without
    /// reading any file. Cheap: one directory walk plus fast fields.
    pub fn pending(&self, searcher: &Searcher) -> Result<usize> {
        let mut indexed = self.indexed(searcher)?;
        let mut n = 0;
        for f in self.scan_disk() {
            match (indexed.remove(&path_id(&f.rel)), f.stat) {
                (Some(o), Some((mt, sz))) if o.mtime == mt && o.size == sz => {}
                (None, Some((_, sz))) if sz > MAX_FILE_BYTES => {}
                _ => n += 1,
            }
        }
        Ok(n + indexed.len())
    }

    /// Compare the whole tree with the index. Does not commit.
    pub fn sync(&self, w: &IndexWriter, searcher: &Searcher) -> Result<SyncStats> {
        let t = std::time::Instant::now();
        let mut indexed = self.indexed(searcher)?;
        let t_indexed = t.elapsed();
        let disk = self.scan_disk();
        log::debug!("sync: read index meta {:.2?}, walk {} files {:.2?}", t_indexed, disk.len(), t.elapsed() - t_indexed);
        let mut st = SyncStats::default();
        let mut items = Vec::new();
        for f in disk {
            let old = indexed.remove(&path_id(&f.rel));
            // Fast path: listing metadata says unchanged -> don't even queue it.
            if let (Some(o), Some((mt, sz))) = (&old, f.stat) {
                if o.mtime == mt && o.size == sz {
                    st.unchanged += 1;
                    continue;
                }
            }
            items.push((f.rel, f.abs, old));
        }
        self.apply(w, items, &mut st)?;
        if !indexed.is_empty() {
            w.run(indexed.keys().map(|&pid| self.delete_file_op(pid)))?;
            st.removed += indexed.len();
        }
        Ok(st)
    }

    /// Targeted update for a set of changed paths (watch mode). Does not commit.
    pub fn update_paths(&self, w: &IndexWriter, searcher: &Searcher, rels: &[String]) -> Result<SyncStats> {
        let mut st = SyncStats::default();
        let mut items = vec![];
        let mut removed = vec![];
        for rel in rels {
            let abs = self.root.join(rel);
            let old = self.meta_of(searcher, rel)?;
            if abs.is_file() && self.is_included(rel) {
                items.push((rel.clone(), abs, old));
            } else if old.is_some() {
                removed.push(self.delete_file_op(path_id(rel)));
            }
        }
        if !removed.is_empty() {
            st.removed = removed.len();
            w.run(removed)?;
        }
        self.apply(w, items, &mut st)?;
        Ok(st)
    }

    fn meta_of(&self, searcher: &Searcher, rel: &str) -> Result<Option<FileMeta>> {
        let hits = searcher.search(&*self.term_q(self.f.key, rel), &DocSetCollector)?;
        match hits.into_iter().next() {
            Some(addr) => Ok(Some(self.file_meta(searcher, addr)?)),
            None => Ok(None),
        }
    }

    // ---------- reading ----------

    fn term_q(&self, field: Field, text: &str) -> Box<dyn Query> {
        Box::new(TermQuery::new(Term::from_field_text(field, text), IndexRecordOption::Basic))
    }

    fn docs_matching(&self, searcher: &Searcher, q: &dyn Query) -> Result<Vec<TantivyDocument>> {
        searcher
            .search(q, &DocSetCollector)?
            .into_iter()
            .map(|a| Ok(searcher.doc(a)?))
            .collect()
    }

    /// The `doc` record of a file.
    pub fn doc_record(&self, searcher: &Searcher, rel: &str) -> Result<Option<TantivyDocument>> {
        let hits = searcher.search(&*self.term_q(self.f.key, rel), &DocSetCollector)?;
        match hits.into_iter().next() {
            Some(a) => Ok(Some(searcher.doc(a)?)),
            None => Ok(None),
        }
    }

    pub fn str_field(&self, d: &TantivyDocument, f: Field) -> String {
        d.get_first(f).and_then(|v| v.as_str()).unwrap_or_default().to_string()
    }

    fn str_all(&self, d: &TantivyDocument, f: Field) -> Vec<String> {
        d.get_all(f).filter_map(|v| v.as_str().map(str::to_string)).collect()
    }

    fn doc_links(&self, d: &TantivyDocument) -> Vec<Link> {
        serde_json::from_str(&self.str_field(d, self.f.links_json)).unwrap_or_default()
    }

    fn doc_ref(&self, d: &TantivyDocument) -> DocRef {
        DocRef { path: self.str_field(d, self.f.doc), title: self.str_field(d, self.f.title) }
    }

    fn any_of(&self, field: Field, keys: &[String]) -> BooleanQuery {
        BooleanQuery::new(keys.iter().map(|k| (Occur::Should, self.term_q(field, k))).collect())
    }

    /// Documents answering to a link key.
    fn resolve_key(&self, searcher: &Searcher, key: &str) -> Result<Vec<DocRef>> {
        let mut out: Vec<DocRef> = self
            .docs_matching(searcher, &*self.term_q(self.f.ident, key))?
            .iter()
            .map(|d| self.doc_ref(d))
            .collect();
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    /// Accepts a file path (relative to cwd or root), a root-relative path, a note
    /// name, an id or an alias. Returns the root-relative path of the note.
    pub fn resolve_note(&self, searcher: &Searcher, arg: &str) -> Result<String> {
        let arg = arg.trim().trim_start_matches("[[").trim_end_matches("]]");
        let as_file = std::path::absolute(arg).ok().filter(|p| p.is_file());
        if let Some(rel) = as_file.as_deref().and_then(|p| self.rel(p)) {
            if self.doc_record(searcher, &rel)?.is_some() {
                return Ok(rel);
            }
        }
        let norm = arg.replace('\\', "/");
        let norm = norm.split('#').next().unwrap_or(&norm);
        let mut keys = vec![];
        if let Some(k) = links::wiki_key(norm) {
            keys.push(k);
        }
        keys.push(links::path_key(norm));
        for k in keys {
            let docs = self.resolve_key(searcher, &k)?;
            match docs.len() {
                0 => continue,
                1 => return Ok(docs[0].path.clone()),
                _ => {
                    let paths: Vec<_> = docs.iter().map(|d| d.path.as_str()).collect();
                    bail!("'{arg}' is ambiguous: {}", paths.join(", "));
                }
            }
        }
        bail!("no indexed note matches '{arg}'")
    }

    /// Natural-language query: every content term is optional (OR) and BM25 ranks
    /// sections by how many rare terms they share with the question. Whole words that
    /// appear verbatim get a phrase bonus; title and heading matches weigh more.
    fn question_query(&self, q: &str) -> Result<Option<Box<dyn Query>>> {
        let f = &self.f;
        let fields = [(f.title, 3.0f32), (f.heading, 2.0), (f.body, 1.0)];
        let mut should: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        let mut seen = HashSet::new();
        for word in q.split_whitespace() {
            let mut cs = word.chars();
            if let (Some(c), None) = (cs.next(), cs.next()) {
                if tokenizer::is_cjk(c) {
                    // a lone CJK char has no term of its own (index is bigrams)
                    let pat = format!("{c}|{c}.|.{c}");
                    for (fld, boost) in fields {
                        let rq = RegexQuery::from_pattern(&pat, fld)?;
                        should.push((Occur::Should, Box::new(BoostQuery::new(Box::new(rq), boost * 0.5))));
                    }
                    continue;
                }
            }
            let toks: Vec<String> = tokenizer::tokenize(word).into_iter().map(|t| t.text).collect();
            for t in &toks {
                if STOP_TERMS.contains(&t.as_str()) || !seen.insert(t.clone()) {
                    continue;
                }
                // "1", "03": short bare numbers say little about the topic but match
                // titles like "note 1" strongly; keep them, at a low weight.
                let w = if t.len() <= 2 && t.bytes().all(|b| b.is_ascii_digit()) { 0.3 } else { 1.0 };
                for (fld, boost) in fields {
                    let tq = TermQuery::new(Term::from_field_text(fld, t), IndexRecordOption::WithFreqs);
                    should.push((Occur::Should, Box::new(BoostQuery::new(Box::new(tq), boost * w))));
                }
            }
            if toks.len() >= 2 {
                let terms: Vec<Term> = toks.iter().map(|t| Term::from_field_text(f.body, t)).collect();
                should.push((Occur::Should, Box::new(BoostQuery::new(Box::new(PhraseQuery::new(terms)), 1.5))));
            }
        }
        if should.is_empty() {
            return Ok(None);
        }
        Ok(Some(Box::new(BooleanQuery::new(should))))
    }

    fn text_query(&self, q: &str, syntax: bool) -> Result<Box<dyn Query>> {
        let f = &self.f;
        if syntax {
            let mut qp = QueryParser::for_index(&self.index, vec![f.title, f.heading, f.body, f.tags]);
            qp.set_conjunction_by_default();
            qp.set_field_boost(f.title, 3.0);
            qp.set_field_boost(f.heading, 2.0);
            Ok(qp.parse_query_lenient(q).0)
        } else {
            self.question_query(q)?
                .with_context(|| format!("query \"{q}\" has no searchable words"))
        }
    }

    /// Ranked section addresses for one query.
    fn ranked(
        &self,
        searcher: &Searcher,
        q: &str,
        n: usize,
        tags: &[String],
        syntax: bool,
    ) -> Result<(usize, Vec<(f32, DocAddress)>)> {
        let f = &self.f;
        let mut clauses: Vec<(Occur, Box<dyn Query>)> =
            vec![(Occur::Must, self.text_query(q, syntax)?), (Occur::Must, self.term_q(f.kind, KIND_SEC))];
        for t in tags {
            clauses.push((Occur::Must, self.term_q(f.tags, &t.trim_start_matches('#').to_lowercase())));
        }
        let query = BooleanQuery::new(clauses);
        let (top, total) = searcher.search(&query, &(TopDocs::with_limit(n).order_by_score(), Count))?;
        Ok((total, top))
    }

    /// One or more queries (e.g. the same question phrased with synonyms or in
    /// Korean and English). A single query is ranked by BM25; several are fused by
    /// reciprocal rank (each list votes 1/(60+rank)), so a section found by several
    /// phrasings rises to the top. `total` = distinct sections matched.
    ///
    /// `syntax`: tantivy query language (AND by default, "phrase", -not, field:x).
    /// Otherwise each query is a natural-language question (terms OR-ed, BM25).
    pub fn search(
        &self,
        searcher: &Searcher,
        queries: &[String],
        limit: usize,
        tags: &[String],
        syntax: bool,
    ) -> Result<(usize, Vec<Hit>)> {
        let f = &self.f;
        // Over-fetch, then keep at most 2 sections per note so one long note cannot
        // crowd out everything else.
        let fetch = limit * 4;
        let mut fused: HashMap<DocAddress, (f32, Vec<usize>)> = HashMap::new();
        let mut total = 0;
        for (qi, q) in queries.iter().enumerate() {
            let (t, top) = self.ranked(searcher, q, fetch, tags, syntax)?;
            total = total.max(t);
            for (rank, (score, addr)) in top.into_iter().enumerate() {
                let e = fused.entry(addr).or_insert((0.0, vec![]));
                e.0 += if queries.len() == 1 { score } else { 1.0 / (60.0 + rank as f32) };
                e.1.push(qi + 1);
            }
        }
        if queries.len() > 1 {
            total = fused.len().max(total);
        }
        let mut order: Vec<(DocAddress, (f32, Vec<usize>))> = fused.into_iter().collect();
        order.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0).then(a.0.cmp(&b.0)));

        let mut per_doc: HashMap<String, usize> = HashMap::new();
        let mut doc_cache: HashMap<String, (Vec<DocRef>, usize)> = HashMap::new();
        let mut hits = Vec::new();
        for (addr, (score, matched)) in order {
            if hits.len() >= limit {
                break;
            }
            let d: TantivyDocument = searcher.doc(addr)?;
            let path = self.str_field(&d, f.doc);
            let n = per_doc.entry(path.clone()).or_default();
            if *n >= 2 {
                continue;
            }
            *n += 1;
            if !doc_cache.contains_key(&path) {
                let info = self.doc_graph_info(searcher, &path)?;
                doc_cache.insert(path.clone(), info);
            }
            let (links_to, backlinks) = doc_cache[&path].clone();
            let title = self.str_field(&d, f.title);
            let mut heading = self.str_field(&d, f.heading);
            // "Title > Sub" under an H1 equal to the title: the title is shown already
            if heading == title {
                heading.clear();
            } else if let Some(rest) = heading.strip_prefix(&format!("{title} > ")) {
                heading = rest.to_string();
            }
            hits.push(Hit {
                title,
                heading,
                line: d.get_first(f.line).and_then(|v| v.as_u64()).unwrap_or(1),
                score,
                matched_queries: if queries.len() > 1 { matched } else { vec![] },
                tags: self.str_all(&d, f.tags),
                text: self.str_field(&d, f.body),
                links_to,
                backlinks,
                path,
            });
        }
        Ok((total, hits))
    }

    /// Resolved outgoing links and backlink count of a note.
    fn doc_graph_info(&self, searcher: &Searcher, path: &str) -> Result<(Vec<DocRef>, usize)> {
        let Some(rec) = self.doc_record(searcher, path)? else { return Ok((vec![], 0)) };
        let mut to: Vec<DocRef> = Vec::new();
        let mut seen = HashSet::new();
        for l in self.doc_links(&rec) {
            if seen.insert(l.key.clone()) {
                for r in self.resolve_key(searcher, &l.key)? {
                    if r.path != path && !to.iter().any(|x| x.path == r.path) {
                        to.push(r);
                    }
                }
            }
        }
        let idents = self.str_all(&rec, self.f.ident);
        let backlinks = searcher.search(&self.any_of(self.f.links, &idents), &Count)?;
        Ok((to, backlinks))
    }

    /// Highlight ranges of the query terms inside `text` (for terminal output).
    pub fn highlight_ranges(&self, searcher: &Searcher, q: &str, text: &str) -> Vec<std::ops::Range<usize>> {
        let Ok(Some(query)) = self.question_query(q) else { return vec![] };
        let Ok(mut g) = SnippetGenerator::create(searcher, &*query, self.f.body) else { return vec![] };
        g.set_max_num_chars(text.len().max(1));
        g.snippet(text).highlighted().to_vec()
    }

    pub fn outgoing(&self, searcher: &Searcher, rel: &str) -> Result<Vec<ResolvedLink>> {
        let d = self.doc_record(searcher, rel)?.context("not indexed")?;
        let mut cache: HashMap<String, Vec<DocRef>> = HashMap::new();
        let mut out = vec![];
        for link in self.doc_links(&d) {
            let targets = match cache.get(&link.key) {
                Some(t) => t.clone(),
                None => {
                    let t = self.resolve_key(searcher, &link.key)?;
                    cache.insert(link.key.clone(), t.clone());
                    t
                }
            };
            out.push(ResolvedLink { link, targets });
        }
        Ok(out)
    }

    pub fn backlinks(&self, searcher: &Searcher, rel: &str) -> Result<Vec<Backlink>> {
        let d = self.doc_record(searcher, rel)?.context("not indexed")?;
        let idents: HashSet<String> = self.str_all(&d, self.f.ident).into_iter().collect();
        let keys: Vec<String> = idents.iter().cloned().collect();
        let mut out = vec![];
        for src in self.docs_matching(searcher, &self.any_of(self.f.links, &keys))? {
            let r = self.doc_ref(&src);
            for link in self.doc_links(&src) {
                if idents.contains(&link.key) {
                    out.push(Backlink { source: r.path.clone(), source_title: r.title.clone(), link });
                }
            }
        }
        out.sort_by(|a, b| a.source.cmp(&b.source).then(a.link.line.cmp(&b.link.line)));
        Ok(out)
    }

    /// All links whose key no note answers to.
    pub fn broken(&self, searcher: &Searcher) -> Result<Vec<Backlink>> {
        let docs = self.docs_matching(searcher, &*self.term_q(self.f.kind, KIND_DOC))?;
        let known: HashSet<String> = docs.iter().flat_map(|d| self.str_all(d, self.f.ident)).collect();
        let mut out = vec![];
        for d in &docs {
            let r = self.doc_ref(d);
            for link in self.doc_links(d) {
                if !known.contains(&link.key) {
                    out.push(Backlink { source: r.path.clone(), source_title: r.title.clone(), link });
                }
            }
        }
        out.sort_by(|a, b| a.source.cmp(&b.source).then(a.link.line.cmp(&b.link.line)));
        Ok(out)
    }

    pub fn note_count(&self, searcher: &Searcher) -> Result<usize> {
        Ok(searcher.search(&*self.term_q(self.f.kind, KIND_DOC), &Count)?)
    }
}
