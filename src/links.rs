//! Link keys.
//!
//! Links are stored as *keys* that do not depend on which other files exist:
//!
//! * `name:<stem>`       — wiki link `[[Note]]`, resolved by file name or alias
//! * `path:<dir/x.md>`   — path relative to the root (markdown links, `[[dir/x]]`)
//!
//! Every document publishes the keys it answers to (its `ident` field): its path,
//! every path suffix, its stem and its aliases. A link resolves when some document
//! publishes its key. Because nothing is resolved at index time, creating, renaming
//! or deleting a file never leaves stale link data in *other* documents — only the
//! changed file is re-indexed.

const ASSET_EXT: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "svg", "webp", "bmp", "pdf", "mp3", "mp4", "webm", "wav", "zip",
    "canvas", "excalidraw", "base",
];

pub fn stem(path: &str) -> &str {
    let file = path.rsplit('/').next().unwrap_or(path);
    strip_md_ext(file)
}

fn strip_md_ext(s: &str) -> &str {
    for ext in [".md", ".markdown", ".MD"] {
        if let Some(x) = s.strip_suffix(ext) {
            return x;
        }
    }
    s
}

fn extension(s: &str) -> Option<String> {
    let file = s.rsplit('/').next()?;
    let (_, ext) = file.rsplit_once('.')?;
    Some(ext.to_ascii_lowercase())
}

pub fn is_markdown(path: &str) -> bool {
    matches!(extension(path).as_deref(), Some("md" | "markdown"))
}

fn is_asset(target: &str) -> bool {
    extension(target).is_some_and(|e| ASSET_EXT.contains(&e.as_str()))
}

pub fn name_key(name: &str) -> String {
    format!("name:{}", name.trim().to_lowercase())
}

pub fn path_key(rel: &str) -> String {
    format!("path:{}", rel.to_lowercase())
}

/// Collapse `.` / `..`, use `/`. Returns None when the path escapes the root.
pub fn normalize(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

fn with_md_ext(p: &str) -> String {
    if is_markdown(p) { p.to_string() } else { format!("{p}.md") }
}

pub fn wiki_key(target: &str) -> Option<String> {
    if is_asset(target) {
        return None;
    }
    if target.contains('/') {
        Some(path_key(&with_md_ext(&normalize(target)?)))
    } else {
        Some(name_key(strip_md_ext(target)))
    }
}

pub fn md_link_key(source_rel: &str, target: &str) -> Option<String> {
    if is_asset(target) {
        return None;
    }
    if extension(target).is_some() && !is_markdown(target) {
        return None; // some other file type
    }
    let joined = if let Some(abs) = target.strip_prefix('/') {
        abs.to_string()
    } else {
        let dir = source_rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        format!("{dir}/{target}")
    };
    // A link escaping the root can never resolve; keep it so it shows as broken.
    let norm = normalize(&joined).unwrap_or_else(|| joined.clone());
    Some(path_key(&with_md_ext(&norm)))
}

/// Keys a document answers to.
pub fn idents(rel_path: &str, id: Option<&str>, aliases: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(id) = id {
        out.push(name_key(id));
    }
    let segs: Vec<&str> = rel_path.split('/').collect();
    for i in 0..segs.len() {
        out.push(path_key(&segs[i..].join("/")));
    }
    out.push(name_key(stem(rel_path)));
    for a in aliases {
        out.push(name_key(a));
    }
    out.sort();
    out.dedup();
    out
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(wiki_key("Foo Bar"), Some("name:foo bar".into()));
        assert_eq!(wiki_key("dir/Foo"), Some("path:dir/foo.md".into()));
        assert_eq!(wiki_key("img.png"), None);
        assert_eq!(md_link_key("a/b/x.md", "../c.md"), Some("path:a/c.md".into()));
        assert_eq!(md_link_key("a/x.md", "/root"), Some("path:root.md".into()));
        assert_eq!(md_link_key("x.md", "file.txt"), None);
        assert_eq!(
            idents("a/b/Note.md", Some("ID-1"), &["N".into()]),
            vec!["name:id-1", "name:n", "name:note", "path:a/b/note.md", "path:b/note.md", "path:note.md"]
        );
        assert_eq!(percent_decode("my%20note.md"), "my note.md");
        assert_eq!(percent_decode("100%"), "100%");
    }
}
