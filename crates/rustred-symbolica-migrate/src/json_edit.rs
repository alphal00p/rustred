//! Exact edits of JSON manifests: replace the text of chosen scalar values
//! and keep every other byte (key order, spacing, number spelling).
//!
//! RustRed reads `library.json` with serde (unknown fields refused) and
//! writes it pretty-printed; re-serializing could reorder or respell other
//! values, so the converter edits the value spans in place and then checks
//! that the result parses to the original document with exactly the edited
//! values changed.

use std::ops::Range;

use crate::error::{Error, Result};

/// One step of a path into a document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seg {
    Key(String),
    Index(usize),
}

impl Seg {
    pub fn key(&self) -> Option<&str> {
        match self {
            Seg::Key(k) => Some(k),
            Seg::Index(_) => None,
        }
    }
    pub fn index(&self) -> Option<usize> {
        match self {
            Seg::Index(i) => Some(*i),
            Seg::Key(_) => None,
        }
    }
}

fn err(what: impl Into<String>, at: usize) -> Error {
    Error::Json {
        what: format!("{} at byte {at}", what.into()),
    }
}

/// The visitor of [`scan`]: path, raw scalar text and its byte span.
pub type Visit<'v, 'a> = dyn FnMut(&[Seg], &'a [u8], Range<usize>) + 'v;

struct Parser<'a, 'v> {
    t: &'a [u8],
    i: usize,
    path: Vec<Seg>,
    visit: &'v mut Visit<'v, 'a>,
}

impl<'a> Parser<'a, '_> {
    fn ws(&mut self) {
        while self.i < self.t.len() && matches!(self.t[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn peek(&self) -> Result<u8> {
        self.t.get(self.i).copied().ok_or_else(|| err("unexpected end", self.i))
    }

    fn string_span(&mut self) -> Result<Range<usize>> {
        let start = self.i;
        if self.peek()? != b'"' {
            return Err(err("expected a string", self.i));
        }
        self.i += 1;
        loop {
            match self.peek()? {
                b'"' => {
                    self.i += 1;
                    return Ok(start..self.i);
                }
                b'\\' => self.i += 2,
                _ => self.i += 1,
            }
        }
    }

    fn value(&mut self, depth: usize) -> Result<()> {
        if depth > 512 {
            return Err(err("nesting too deep", self.i));
        }
        self.ws();
        match self.peek()? {
            b'{' => {
                self.i += 1;
                self.ws();
                if self.peek()? == b'}' {
                    self.i += 1;
                    return Ok(());
                }
                loop {
                    self.ws();
                    let span = self.string_span()?;
                    let key = decode_string(&self.t[span.clone()]).ok_or_else(|| err("invalid key", span.start))?;
                    self.ws();
                    if self.peek()? != b':' {
                        return Err(err("expected ':'", self.i));
                    }
                    self.i += 1;
                    self.path.push(Seg::Key(key));
                    self.value(depth + 1)?;
                    self.path.pop();
                    self.ws();
                    match self.peek()? {
                        b',' => self.i += 1,
                        b'}' => {
                            self.i += 1;
                            return Ok(());
                        }
                        _ => return Err(err("expected ',' or '}'", self.i)),
                    }
                }
            }
            b'[' => {
                self.i += 1;
                self.ws();
                if self.peek()? == b']' {
                    self.i += 1;
                    return Ok(());
                }
                let mut index = 0;
                loop {
                    self.path.push(Seg::Index(index));
                    self.value(depth + 1)?;
                    self.path.pop();
                    index += 1;
                    self.ws();
                    match self.peek()? {
                        b',' => self.i += 1,
                        b']' => {
                            self.i += 1;
                            return Ok(());
                        }
                        _ => return Err(err("expected ',' or ']'", self.i)),
                    }
                }
            }
            b'"' => {
                let span = self.string_span()?;
                (self.visit)(&self.path, &self.t[span.clone()], span);
                Ok(())
            }
            _ => {
                let start = self.i;
                while self.i < self.t.len()
                    && matches!(self.t[self.i], b'-' | b'+' | b'.' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z')
                {
                    self.i += 1;
                }
                if self.i == start {
                    return Err(err("unexpected character", start));
                }
                (self.visit)(&self.path, &self.t[start..self.i], start..self.i);
                Ok(())
            }
        }
    }
}

/// Decode a JSON string literal (quotes included).
pub fn decode_string(raw: &[u8]) -> Option<String> {
    if raw.len() >= 2 && !raw.contains(&b'\\') {
        return std::str::from_utf8(&raw[1..raw.len() - 1]).ok().map(str::to_owned);
    }
    serde_json::from_slice::<String>(raw).ok()
}

/// Visit every scalar (string literal with its quotes, number, `true`,
/// `false`, `null`) with its path and byte span.
pub fn scan<'a, 'v>(text: &'a [u8], visit: &'v mut Visit<'v, 'a>) -> Result<()> {
    let mut p = Parser {
        t: text,
        i: 0,
        path: Vec::new(),
        visit,
    };
    p.value(0)?;
    p.ws();
    if p.i != text.len() {
        return Err(err("trailing characters", p.i));
    }
    Ok(())
}

/// Replace the given spans (non-overlapping) by new texts.
pub fn apply(text: &[u8], mut edits: Vec<(Range<usize>, String)>) -> Result<Vec<u8>> {
    edits.sort_by_key(|(r, _)| r.start);
    let mut out = Vec::with_capacity(text.len() + 64);
    let mut at = 0;
    for (r, new) in &edits {
        if r.start < at {
            return Err(err("overlapping edits", r.start));
        }
        out.extend_from_slice(&text[at..r.start]);
        out.extend_from_slice(new.as_bytes());
        at = r.end;
    }
    out.extend_from_slice(&text[at..]);
    Ok(out)
}

/// Check that `edited` equals `original` with exactly `changes` (path, new
/// value) applied, comparing parsed documents.
pub fn verify(original: &[u8], edited: &[u8], changes: &[(Vec<Seg>, serde_json::Value)]) -> Result<()> {
    let mut expect: serde_json::Value =
        serde_json::from_slice(original).map_err(|e| Error::Json { what: e.to_string() })?;
    let got: serde_json::Value =
        serde_json::from_slice(edited).map_err(|e| Error::Json { what: e.to_string() })?;
    for (path, value) in changes {
        let mut v = &mut expect;
        for s in path {
            v = match s {
                Seg::Key(k) => v.get_mut(k.as_str()),
                Seg::Index(i) => v.get_mut(*i),
            }
            .ok_or_else(|| Error::Json {
                what: format!("edited path {path:?} missing"),
            })?;
        }
        *v = value.clone();
    }
    if expect != got {
        return Err(Error::Json {
            what: "edited document differs beyond the intended values".into(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_keep_layout() {
        let text = br#"{
 "a": 6,
 "b": [ {"bytes": 10, "file": "x\"y"}, {"bytes": 20} ],
 "c": {"d": null}
}
"#;
        let mut found = Vec::new();
        scan(text, &mut |p, raw, span| found.push((p.to_vec(), raw.to_vec(), span))).unwrap();
        assert_eq!(found.len(), 5);
        let a = found.iter().find(|(p, _, _)| p == &vec![Seg::Key("a".into())]).unwrap();
        let b1 = found
            .iter()
            .find(|(p, _, _)| p == &vec![Seg::Key("b".into()), Seg::Index(1), Seg::Key("bytes".into())])
            .unwrap();
        let f = found
            .iter()
            .find(|(p, _, _)| p.last() == Some(&Seg::Key("file".into())))
            .unwrap();
        assert_eq!(decode_string(&f.1).unwrap(), "x\"y");
        let edited = apply(text, vec![(a.2.clone(), "11".into()), (b1.2.clone(), "7".into())]).unwrap();
        let expect = String::from_utf8(text.to_vec()).unwrap().replace("\"a\": 6", "\"a\": 11").replace("\"bytes\": 20", "\"bytes\": 7");
        assert_eq!(String::from_utf8(edited.clone()).unwrap(), expect);
        verify(
            text,
            &edited,
            &[
                (a.0.clone(), serde_json::json!(11)),
                (b1.0.clone(), serde_json::json!(7)),
            ],
        )
        .unwrap();
        assert!(verify(text, &edited, &[(a.0.clone(), serde_json::json!(11))]).is_err());
    }
}
