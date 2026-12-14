//! Mixed-script tokenizer.
//!
//! * Latin / digits: split on non-alphanumerics, lowercased.
//! * CJK (Hangul, Han, Kana): overlapping character bigrams, the same strategy as
//!   Lucene's CJKAnalyzer. Korean words carry particles ("검색기를"), so whole-word
//!   tokens would rarely match; bigrams make "검색기" find "검색기를" with no dictionary.
//!
//! The query parser runs the same tokenizer, and a multi-token word becomes a
//! phrase query, so "검색기" matches the consecutive bigrams "검색" "색기".

use tantivy::tokenizer::{Token, TokenStream, Tokenizer};

pub const NAME: &str = "mixed_cjk";
const MAX_TOKEN_LEN: usize = 40;

#[derive(Clone, Default)]
pub struct MixedCjkTokenizer;

pub struct VecTokenStream {
    tokens: Vec<Token>,
    idx: usize,
}

impl TokenStream for VecTokenStream {
    fn advance(&mut self) -> bool {
        if self.idx < self.tokens.len() {
            self.idx += 1;
            true
        } else {
            false
        }
    }
    fn token(&self) -> &Token {
        &self.tokens[self.idx - 1]
    }
    fn token_mut(&mut self) -> &mut Token {
        &mut self.tokens[self.idx - 1]
    }
}

impl Tokenizer for MixedCjkTokenizer {
    type TokenStream<'a> = VecTokenStream;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> VecTokenStream {
        VecTokenStream { tokens: tokenize(text), idx: 0 }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Kind {
    Word,
    Cjk,
    Other,
}

pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x11FF   // Hangul Jamo
        | 0x3040..=0x30FF // Hiragana, Katakana
        | 0x3130..=0x318F // Hangul Compatibility Jamo
        | 0x3400..=0x4DBF // CJK Ext A
        | 0x4E00..=0x9FFF // CJK Unified
        | 0xAC00..=0xD7AF // Hangul Syllables
        | 0xF900..=0xFAFF // CJK Compatibility
    )
}

fn kind(c: char) -> Kind {
    if is_cjk(c) {
        Kind::Cjk
    } else if c.is_alphanumeric() || c == '_' {
        Kind::Word
    } else {
        Kind::Other
    }
}

pub fn tokenize(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0;
    while i < chars.len() {
        let k = kind(chars[i].1);
        if k == Kind::Other {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && kind(chars[i].1) == k {
            i += 1;
        }
        let run = &chars[start..i];
        let end_byte = |j: usize| if j < chars.len() { chars[j].0 } else { text.len() };
        match k {
            Kind::Word => {
                let from = run[0].0;
                let to = end_byte(i);
                let s = &text[from..to];
                if s.len() <= MAX_TOKEN_LEN {
                    push(&mut out, &mut pos, s.to_lowercase(), from, to);
                }
            }
            Kind::Cjk => {
                if run.len() == 1 {
                    let from = run[0].0;
                    push(&mut out, &mut pos, text[from..end_byte(i)].to_string(), from, end_byte(i));
                } else {
                    for w in 0..run.len() - 1 {
                        let from = run[w].0;
                        let to = end_byte(start + w + 2);
                        push(&mut out, &mut pos, text[from..to].to_string(), from, to);
                    }
                }
            }
            Kind::Other => unreachable!(),
        }
    }
    out
}

fn push(out: &mut Vec<Token>, pos: &mut usize, text: String, from: usize, to: usize) {
    out.push(Token {
        offset_from: from,
        offset_to: to,
        position: *pos,
        text,
        position_length: 1,
    });
    *pos += 1;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(s: &str) -> Vec<String> {
        tokenize(s).into_iter().map(|t| t.text).collect()
    }

    #[test]
    fn mixed() {
        assert_eq!(texts("Rust 검색기를 만들자"), vec!["rust", "검색", "색기", "기를", "만들", "들자"]);
        assert_eq!(texts("a 한 B"), vec!["a", "한", "b"]);
        assert_eq!(texts("Tantivy-인덱스"), vec!["tantivy", "인덱", "덱스"]);
        assert_eq!(texts("2024년 3월 API2024 v1.2"), vec!["2024", "년", "3", "월", "api2024", "v1", "2"]);
        assert_eq!(texts("Rust검색"), vec!["rust", "검색"]);
    }
}
