//! Markdown -> searchable fields + outgoing links.

use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};

use crate::links;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkKind {
    Wiki,
    Markdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Link {
    /// Resolution key, see `links` module (`name:foo` / `path:dir/foo.md`).
    pub key: String,
    /// Target exactly as written.
    pub raw: String,
    pub anchor: Option<String>,
    pub line: usize,
    pub kind: LinkKind,
    /// Byte offset in the file, for ordering only.
    #[serde(skip)]
    pub pos: usize,
}

/// A retrievable chunk: one heading section (long ones split at paragraphs).
/// `text` is the original markdown, so a reader sees code blocks and links intact.
#[derive(Debug, Clone)]
pub struct Section {
    /// Heading path, e.g. "설계 > 성능". Empty for text before the first heading.
    pub heading: String,
    pub text: String,
    /// 1-based line in the source file.
    pub line: usize,
}

#[derive(Debug, Default)]
pub struct ParsedDoc {
    pub id: Option<String>,
    pub title: String,
    pub aliases: Vec<String>,
    pub tags: Vec<String>,
    pub links: Vec<Link>,
    pub sections: Vec<Section>,
}

/// Target size of a section chunk, in chars. Large enough to hold an answer with its
/// context, small enough that a search result does not flood the reader.
pub const CHUNK_CHARS: usize = 1200;

#[derive(Deserialize, Default)]
struct FrontMatter {
    /// Stable id for links that survive renames: `[[id]]`.
    id: Option<serde_yaml_ng::Value>,
    title: Option<String>,
    #[serde(default)]
    tags: OneOrMany,
    #[serde(default)]
    aliases: OneOrMany,
}

#[derive(Deserialize, Default)]
#[serde(untagged)]
enum OneOrMany {
    #[default]
    None,
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            OneOrMany::None => vec![],
            // `tags: a, b` and `tags: a b` are both common in the wild
            OneOrMany::One(s) => s
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            OneOrMany::Many(v) => v,
        }
    }
}

/// Split `---\n yaml \n---` front matter off the content. Returns (yaml, body, body_offset).
fn split_front_matter(content: &str) -> (Option<&str>, &str, usize) {
    let rest = match content.strip_prefix("---\n").or_else(|| content.strip_prefix("---\r\n")) {
        Some(r) => r,
        None => return (None, content, 0),
    };
    let start = content.len() - rest.len();
    let mut off = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            let yaml = &rest[..off];
            let body_start = start + off + line.len();
            return (Some(yaml), &content[body_start..], body_start);
        }
        off += line.len();
    }
    (None, content, 0)
}

pub fn parse(rel_path: &str, content: &str) -> ParsedDoc {
    let (yaml, body_src, body_off) = split_front_matter(content);
    let fm: FrontMatter = yaml
        .and_then(|y| serde_yaml_ng::from_str(y).ok())
        .unwrap_or_default();

    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(content.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let line_of = |byte: usize| line_starts.partition_point(|&s| s <= byte);

    let id = match &fm.id {
        Some(serde_yaml_ng::Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(serde_yaml_ng::Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    let mut doc = ParsedDoc {
        id,
        aliases: fm.aliases.into_vec(),
        tags: fm.tags.into_vec(),
        ..Default::default()
    };
    let mut first_h1: Option<String> = None;
    let mut code_ranges: Vec<Range<usize>> = Vec::new();
    // (byte offset of heading start, level, heading text)
    let mut bounds: Vec<(usize, u32, String)> = Vec::new();

    let mut in_heading: Option<(usize, u32, String)> = None;
    let mut in_code_block: Option<usize> = None;

    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for (ev, range) in Parser::new_ext(body_src, opts).into_offset_iter() {
        let abs = range.start + body_off..range.end + body_off;
        match ev {
            Event::Start(Tag::Heading { level, .. }) => {
                in_heading = Some((abs.start, level as u32, String::new()))
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((start, lvl, h)) = in_heading.take() {
                    let h = h.trim().to_string();
                    if lvl == 1 && first_h1.is_none() {
                        first_h1 = Some(h.clone());
                    }
                    bounds.push((start, lvl, h));
                }
            }
            Event::Start(Tag::CodeBlock(_)) => in_code_block = Some(abs.start),
            Event::End(TagEnd::CodeBlock) => {
                if let Some(s) = in_code_block.take() {
                    code_ranges.push(s..abs.end);
                }
            }
            Event::Code(t) => {
                if let Some((_, _, h)) = in_heading.as_mut() {
                    h.push_str(&t);
                }
                code_ranges.push(abs);
            }
            Event::Text(t) => {
                if let Some((_, _, h)) = in_heading.as_mut() {
                    h.push_str(&t);
                }
                if in_code_block.is_none() {
                    extract_inline_tags(&t, &mut doc.tags);
                }
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                if let Some(l) = markdown_link(rel_path, &dest_url, line_of(abs.start), abs.start) {
                    doc.links.push(l);
                }
            }
            _ => {}
        }
    }

    // Wiki links are not CommonMark: scan the raw text, skipping code.
    let mut search_from = body_off;
    while let Some(rel_open) = content[search_from..].find("[[") {
        let open = search_from + rel_open;
        let Some(rel_close) = content[open + 2..].find("]]") else { break };
        let close = open + 2 + rel_close;
        search_from = close + 2;
        let inner = &content[open + 2..close];
        if inner.contains('\n') || code_ranges.iter().any(|r| r.contains(&open)) {
            search_from = open + 2;
            continue;
        }
        if let Some(l) = wiki_link(inner, line_of(open), open) {
            doc.links.push(l);
        }
    }
    doc.links.sort_by_key(|l| l.pos);

    // Sections: [heading_i, heading_i+1), plus any preamble before the first heading.
    let mut stack: Vec<(u32, String)> = Vec::new();
    let mut starts: Vec<(usize, String)> = vec![(body_off, String::new())];
    for (start, lvl, h) in &bounds {
        while stack.last().is_some_and(|(l, _)| l >= lvl) {
            stack.pop();
        }
        stack.push((*lvl, h.clone()));
        let path: Vec<&str> = stack.iter().map(|(_, h)| h.as_str()).filter(|h| !h.is_empty()).collect();
        starts.push((*start, path.join(" > ")));
    }
    for (i, (start, heading)) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map(|(s, _)| *s).unwrap_or(content.len());
        for (off, chunk) in chunk_text(&content[*start..end], CHUNK_CHARS) {
            if chunk.trim().is_empty() {
                continue;
            }
            doc.sections.push(Section {
                heading: heading.clone(),
                text: chunk.trim_end().to_string(),
                line: line_of(start + off),
            });
        }
    }

    doc.title = fm
        .title
        .filter(|t| !t.trim().is_empty())
        .or(first_h1)
        .unwrap_or_else(|| links::stem(rel_path).to_string());

    for t in doc.tags.iter_mut() {
        *t = t.trim_start_matches('#').to_lowercase();
    }
    doc.tags.retain(|t| !t.is_empty());
    doc.tags.sort();
    doc.tags.dedup();
    doc
}

/// Split at blank lines into pieces of at most ~`max` chars; a single oversized
/// paragraph is cut at a line break (or char boundary) near the limit.
/// Returns (byte offset within `text`, piece).
pub fn chunk_text(text: &str, max: usize) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let rest = &text[start..];
        if rest.chars().count() <= max {
            out.push((start, rest));
            break;
        }
        // byte index of the `max`-th char
        let limit = rest.char_indices().nth(max).map(|(i, _)| i).unwrap_or(rest.len());
        let window = &rest[..limit];
        let cut = window
            .rfind("\n\n")
            .filter(|&i| i > limit / 3)
            .map(|i| i + 2)
            .or_else(|| window.rfind('\n').filter(|&i| i > limit / 3).map(|i| i + 1))
            .unwrap_or(limit);
        out.push((start, &rest[..cut]));
        start += cut;
    }
    out
}

/// `#tag`, `#nested/tag`, `#한글태그` preceded by start or whitespace.
fn extract_inline_tags(text: &str, out: &mut Vec<String>) {
    let mut prev_ws = true;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '#' && prev_ws {
            let start = i + 1;
            let mut end = start;
            while let Some(&(j, d)) = chars.peek() {
                if d.is_alphanumeric() || matches!(d, '_' | '-' | '/') {
                    end = j + d.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            let tag = &text[start..end];
            // `#123` is usually an issue number, not a tag
            if !tag.is_empty() && !tag.chars().all(|c| c.is_ascii_digit()) {
                out.push(tag.to_string());
            }
            prev_ws = false;
            continue;
        }
        prev_ws = c.is_whitespace();
    }
}

fn split_anchor(s: &str) -> (&str, Option<String>) {
    match s.split_once('#') {
        Some((t, a)) => (t, Some(a.to_string()).filter(|a| !a.is_empty())),
        None => (s, None),
    }
}

fn wiki_link(inner: &str, line: usize, pos: usize) -> Option<Link> {
    let target = inner.split('|').next()?.trim();
    let (target, anchor) = split_anchor(target);
    let target = target.trim();
    if target.is_empty() {
        return None; // [[#heading]] = same document
    }
    let key = links::wiki_key(target)?;
    Some(Link { key, raw: inner.to_string(), anchor, line, kind: LinkKind::Wiki, pos })
}

fn markdown_link(rel_path: &str, dest: &str, line: usize, pos: usize) -> Option<Link> {
    let dest = dest.trim().trim_start_matches('<').trim_end_matches('>');
    if dest.is_empty() || dest.starts_with('#') || dest.contains("://") || dest.starts_with("mailto:") {
        return None;
    }
    let (target, anchor) = split_anchor(dest);
    let target = links::percent_decode(target);
    let key = links::md_link_key(rel_path, &target)?;
    Some(Link { key, raw: dest.to_string(), anchor, line, kind: LinkKind::Markdown, pos })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_everything() {
        let src = "---\nid: main-1\ntitle: 메인 노트\ntags: [rust, 검색]\naliases: [home]\n---\n# Heading One\n\n본문 #inbox 그리고 [[Other Note#섹션|별칭]] 및 [rel](../b/c.md#x).\n\n```\n[[not a link]]\n```\n\n`[[nope]]` [web](https://x.y)\n";
        let d = parse("a/main.md", src);
        assert_eq!(d.title, "메인 노트");
        assert_eq!(d.id.as_deref(), Some("main-1"));
        assert_eq!(d.aliases, vec!["home"]);
        assert_eq!(d.tags, vec!["inbox", "rust", "검색"]);
        assert_eq!(d.sections.len(), 1);
        assert_eq!(d.sections[0].heading, "Heading One");
        assert_eq!(d.sections[0].line, 7);
        let keys: Vec<_> = d.links.iter().map(|l| l.key.as_str()).collect();
        assert_eq!(keys, vec!["name:other note", "path:b/c.md"]);
        assert_eq!(d.links[0].anchor.as_deref(), Some("섹션"));
        assert_eq!(d.links[0].line, 9);
    }

    #[test]
    fn sections_and_chunks() {
        let src = "intro\n\n# A\na text\n## B\nb text\n# C\nc";
        let d = parse("x.md", src);
        let hs: Vec<_> = d.sections.iter().map(|s| (s.heading.as_str(), s.line)).collect();
        assert_eq!(hs, vec![("", 1), ("A", 3), ("A > B", 5), ("C", 7)]);
        let long = "가".repeat(1000) + "\n\n" + &"나".repeat(1000);
        let c = chunk_text(&long, 1200);
        assert_eq!(c.len(), 2);
        assert!(c[1].1.starts_with('나'));
    }

    #[test]
    fn title_fallbacks() {
        assert_eq!(parse("x/foo.md", "# Bar\ntext").title, "Bar");
        assert_eq!(parse("x/foo.md", "text").title, "foo");
    }
}
