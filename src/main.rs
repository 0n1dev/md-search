mod directory;
mod links;
mod parser;
mod store;
mod tokenizer;
mod watcher;

use std::fmt::Write as _;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use store::{Backlink, Hit, Store};

#[derive(Parser)]
#[command(
    name = "mds",
    version,
    about = "Markdown knowledge search: question -> the note sections that answer it (Tantivy)"
)]
struct Cli {
    /// Notes folder. Default: $MDS_ROOT, else the current directory.
    #[arg(long, short, global = true)]
    root: Option<PathBuf>,
    /// Machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Find the note sections relevant to a question (default output: full section text).
    ///
    /// Words of a query are OR-ed and ranked (BM25): sections sharing more, rarer words
    /// with the query come first. Repeat -q to run several phrasings at once (synonyms,
    /// Korean/English); their results are merged by rank.
    ///
    /// Examples:
    ///   mds search 색인 속도 tantivy
    ///   mds search -q "색인 속도" -q "indexing performance" -q "commit 지연"
    Search {
        /// Query words (one query). Put options before them.
        #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
        words: Vec<String>,
        /// A query; repeat for several phrasings searched together.
        #[arg(short = 'q', long = "query")]
        queries: Vec<String>,
        #[arg(short = 'n', long, default_value_t = 8)]
        limit: usize,
        /// Only notes with this tag (repeatable).
        #[arg(long = "tag", short = 't')]
        tags: Vec<String>,
        /// One line + snippet per result instead of the full section.
        #[arg(long, short)]
        brief: bool,
        /// Query syntax instead of questions: AND by default, "phrase", -exclude, title:x.
        #[arg(long)]
        syntax: bool,
        /// Skip the quick sync before searching.
        #[arg(long)]
        no_sync: bool,
    },
    /// Print a whole note with the notes it links to and the notes linking to it.
    Read { note: String },
    /// Links going out of a note (path, title, id or alias).
    Links { note: String },
    /// Notes that link to a note (path, title, id or alias).
    Backlinks { note: String },
    /// Links that point to no existing note.
    Broken,
    /// Bring the index up to date (only changed files are re-indexed).
    Index {
        /// Drop the index and rebuild from scratch.
        #[arg(long)]
        rebuild: bool,
    },
    /// Watch the notes and keep the index current (searches then skip their own sync).
    /// Runs at below-normal CPU priority so searches are never slowed by indexing.
    Watch {
        /// Debounce window in milliseconds.
        #[arg(long, default_value_t = 400)]
        debounce: u64,
        /// Append the log to <data dir>/watch.log instead of the console
        /// (for running it hidden at logon).
        #[arg(long)]
        log_file: bool,
    },
    /// Show the notes folder, index location, size, watcher state and pending changes.
    Status,
}

fn find_root(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(r) = explicit.or_else(|| std::env::var_os("MDS_ROOT").map(PathBuf::from)) {
        return Ok(r);
    }
    Ok(std::env::current_dir()?)
}

/// Indexing must never compete with the user's interactive work.
fn lower_priority() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS,
        };
        SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let root = find_root(cli.root.clone())?;
    let default_log = if matches!(cli.cmd, Cmd::Watch { .. }) { "info" } else { "warn" };
    let mut lb = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default_log));
    lb.format_target(false);
    // plain messages normally; precise timestamps when debugging with RUST_LOG
    if std::env::var_os("RUST_LOG").is_some() {
        lb.format_timestamp_micros();
    } else {
        lb.format_timestamp(None);
    }
    if let Cmd::Watch { log_file: true, .. } = cli.cmd {
        let data = Store::data_dir(&std::path::absolute(&root)?)?;
        std::fs::create_dir_all(&data)?;
        let f = std::fs::OpenOptions::new().create(true).append(true).open(data.join("watch.log"))?;
        lb.target(env_logger::Target::Pipe(Box::new(f)));
        lb.format_timestamp_secs();
    }
    lb.init();

    let rebuild = matches!(cli.cmd, Cmd::Index { rebuild: true });
    let st = Store::open(&root, rebuild)?;

    match cli.cmd {
        Cmd::Search { words, mut queries, limit, tags, brief, syntax, no_sync } => {
            if !words.is_empty() {
                queries.insert(0, words.join(" "));
            }
            queries.retain(|q| !q.trim().is_empty());
            if queries.is_empty() {
                bail!("give query words or -q \"...\"");
            }
            let backlog = if no_sync { 0 } else { watcher::refresh(&st)? };
            let searcher = st.reader()?.searcher();
            let (total, hits) = st.search(&searcher, &queries, limit, &tags, syntax)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "queries": queries, "total": total, "hits": hits }))?
                );
            } else if brief {
                print_brief(&st, &searcher, &queries.join(" "), total, &hits);
            } else {
                if backlog > 0 {
                    println!("(note: {backlog} changed file(s) are being indexed in the background; results may lag by a few seconds)");
                }
                print!("{}", format_hits(&queries, total, &hits));
            }
        }
        Cmd::Read { note } => {
            watcher::refresh(&st)?;
            let searcher = st.reader()?.searcher();
            let rel = st.resolve_note(&searcher, &note)?;
            let content = std::fs::read_to_string(st.root.join(&rel))?;
            let outgoing = st.outgoing(&searcher, &rel)?;
            let back = st.backlinks(&searcher, &rel)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "path": rel, "content": content, "links_to": outgoing, "linked_from": back
                    }))?
                );
            } else {
                println!("# {rel}\n\n{}\n\n---", content.trim_end());
                println!("Links to:");
                print_outgoing(&outgoing);
                println!("Linked from:");
                print_link_list(&back);
            }
        }
        Cmd::Links { note } => {
            watcher::refresh(&st)?;
            let searcher = st.reader()?.searcher();
            let rel = st.resolve_note(&searcher, &note)?;
            let out = st.outgoing(&searcher, &rel)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("{} — {} link(s)", rel, out.len());
                print_outgoing(&out);
            }
        }
        Cmd::Backlinks { note } => {
            watcher::refresh(&st)?;
            let searcher = st.reader()?.searcher();
            let rel = st.resolve_note(&searcher, &note)?;
            let out = st.backlinks(&searcher, &rel)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("{} — {} backlink(s)", rel, out.len());
                print_link_list(&out);
            }
        }
        Cmd::Broken => {
            watcher::refresh(&st)?;
            let searcher = st.reader()?.searcher();
            let out = st.broken(&searcher)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("{} broken link(s)", out.len());
                print_link_list(&out);
            }
        }
        Cmd::Index { .. } => {
            let t = Instant::now();
            let stats = watcher::sync_once(&st, st.writer()?)?;
            let notes = st.note_count(&st.reader()?.searcher())?;
            eprintln!(
                "{} added, {} updated, {} removed, {} unchanged; {} notes ({:.2?})",
                stats.added, stats.updated, stats.removed, stats.unchanged, notes, t.elapsed()
            );
        }
        Cmd::Watch { debounce, .. } => {
            lower_priority();
            let w = st.writer()?;
            log::info!("watching {} (index: {})", st.root.display(), st.data.display());
            watcher::watch(&st, w, Duration::from_millis(debounce))?;
        }
        Cmd::Status => {
            let reader = st.reader()?;
            let searcher = reader.searcher();
            let writer_free = st.try_writer()?.is_some();
            let size: u64 = std::fs::read_dir(st.data.join("index"))?
                .flatten()
                .filter_map(|e| e.metadata().ok())
                .map(|m| m.len())
                .sum();
            println!("notes folder : {}", st.root.display());
            println!("index        : {} ({:.1} MB)", st.data.display(), size as f64 / 1e6);
            println!("notes indexed: {}", st.note_count(&searcher)?);
            println!("pending      : {} changed file(s)", st.pending(&searcher)?);
            println!(
                "watcher      : {}",
                if writer_free { "not running (searches sync by themselves)" } else { "running (index writer is held)" }
            );
        }
    }
    Ok(())
}

// ---------- output ----------

/// Default search output: written for an LLM (or a person) to read and cite.
fn format_hits(queries: &[String], total: usize, hits: &[Hit]) -> String {
    let qs = queries.iter().map(|q| format!("\"{q}\"")).collect::<Vec<_>>().join(" + ");
    if hits.is_empty() {
        return format!("No sections match {qs}. Try other terms, synonyms, or the English/Korean name.\n");
    }
    let mut out = format!("{total} section(s) matched {qs}; top {}:\n", hits.len());
    for (i, h) in hits.iter().enumerate() {
        let heading = if h.heading.is_empty() { String::new() } else { format!(" › {}", h.heading) };
        let _ = write!(out, "\n## {}. {}{}\n{}:{}", i + 1, h.title, heading, h.path, h.line);
        if !h.matched_queries.is_empty() {
            let m: Vec<String> = h.matched_queries.iter().map(|n| format!("q{n}")).collect();
            let _ = write!(out, " | found by: {}", m.join(","));
        }
        if !h.tags.is_empty() {
            let _ = write!(out, " | tags: {}", h.tags.join(", "));
        }
        if h.backlinks > 0 {
            let _ = write!(out, " | backlinks: {}", h.backlinks);
        }
        if !h.links_to.is_empty() {
            let l: Vec<String> = h.links_to.iter().take(8).map(|d| format!("{} ({})", d.title, d.path)).collect();
            let _ = write!(out, "\nlinks_to: {}", l.join(", "));
        }
        let _ = write!(out, "\n\n{}\n", h.text);
    }
    out
}

fn color() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

fn paint(s: &str, code: &str) -> String {
    if color() { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
}

fn highlight(text: &str, ranges: &[std::ops::Range<usize>]) -> String {
    let (on, off) = if color() { ("\x1b[1;33m", "\x1b[0m") } else { ("[", "]") };
    // CJK bigrams overlap ("검색" + "색기"): merge into one span first.
    let mut sorted = ranges.to_vec();
    sorted.sort_by_key(|r| r.start);
    let mut merged: Vec<std::ops::Range<usize>> = Vec::new();
    for r in sorted {
        match merged.last_mut() {
            Some(m) if r.start <= m.end => m.end = m.end.max(r.end),
            _ => merged.push(r),
        }
    }
    let mut out = String::new();
    let mut last = 0;
    for r in &merged {
        if r.start < last || r.end > text.len() || !text.is_char_boundary(r.start) || !text.is_char_boundary(r.end) {
            continue;
        }
        out.push_str(&text[last..r.start]);
        out.push_str(on);
        out.push_str(&text[r.clone()]);
        out.push_str(off);
        last = r.end;
    }
    out.push_str(&text[last..]);
    out
}

fn print_brief(st: &Store, searcher: &tantivy::Searcher, q: &str, total: usize, hits: &[Hit]) {
    println!("{total} match(es)\n");
    for h in hits {
        let heading = if h.heading.is_empty() { String::new() } else { format!(" › {}", h.heading) };
        let bl = if h.backlinks > 0 { format!("  ←{}", h.backlinks) } else { String::new() };
        println!(
            "{}{}  {}{}  ({:.2})",
            paint(&h.title, "1;36"),
            heading,
            paint(&format!("{}:{}", h.path, h.line), "2"),
            bl,
            h.score
        );
        let flat: String = h.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let cut: String = flat.chars().take(240).collect();
        let ranges = st.highlight_ranges(searcher, q, &cut);
        println!("    {}\n", highlight(&cut, &ranges));
    }
}

fn print_outgoing(out: &[store::ResolvedLink]) {
    if out.is_empty() {
        println!("  (none)");
    }
    for r in out {
        let target = match r.targets.len() {
            0 => paint("BROKEN", "31"),
            1 => format!("{} ({})", r.targets[0].title, r.targets[0].path),
            _ => format!(
                "{} {}",
                paint("AMBIGUOUS", "33"),
                r.targets.iter().map(|t| t.path.as_str()).collect::<Vec<_>>().join(", ")
            ),
        };
        println!("  L{:<5} {} -> {}", r.link.line, r.link.raw, target);
    }
}

fn print_link_list(items: &[Backlink]) {
    if items.is_empty() {
        println!("  (none)");
    }
    for b in items {
        println!("  {}:{}  {}  [{}]", b.source, b.link.line, b.link.raw, b.source_title);
    }
}
