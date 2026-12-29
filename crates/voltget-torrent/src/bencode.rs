// SPDX-License-Identifier: AGPL-3.0-only
//! A strict bencode reader for untrusted input.
//!
//! Everything a torrent or a peer hands VoltGet is read here before any
//! native code sees it, so this reader is deliberately unforgiving: integers
//! in their one canonical form, no duplicate dictionary keys, nothing after
//! the top-level value, and hard limits on nesting and on the number of
//! values, so a hostile file costs a bounded amount of memory and time.
//!
//! Every value remembers where it lies in the input ([`Value::span`]): an
//! info hash is the hash of the info dictionary's bytes exactly as they were
//! written, never of a re-encoding.

use std::ops::Range;

/// How much a document may ask of the reader.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Lists and dictionaries inside one another.
    pub max_depth: usize,
    /// Values of every kind, counted over the whole document.
    pub max_values: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { max_depth: 64, max_values: 4_000_000 }
    }
}

/// Why a document was refused, in a sentence.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("it ends too early")]
    Truncated,
    #[error("it is not bencode")]
    Malformed,
    #[error("a number in it is not written the one valid way")]
    BadInteger,
    #[error("a dictionary in it names the same key twice")]
    DuplicateKey,
    #[error("it nests too deeply")]
    TooDeep,
    #[error("it holds too many values")]
    TooManyValues,
    #[error("there is data after its end")]
    TrailingData,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    List(Vec<Value<'a>>),
    /// In the order written. Keys are unique (checked).
    Dict(Vec<(&'a [u8], Value<'a>)>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Value<'a> {
    pub kind: Kind<'a>,
    /// Where the value lies in the input, end exclusive.
    pub span: Range<usize>,
}

impl<'a> Value<'a> {
    pub fn int(&self) -> Option<i64> {
        match self.kind {
            Kind::Int(i) => Some(i),
            _ => None,
        }
    }

    pub fn bytes(&self) -> Option<&'a [u8]> {
        match self.kind {
            Kind::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn str(&self) -> Option<&'a str> {
        self.bytes().and_then(|b| std::str::from_utf8(b).ok())
    }

    pub fn list(&self) -> Option<&[Value<'a>]> {
        match &self.kind {
            Kind::List(l) => Some(l),
            _ => None,
        }
    }

    pub fn dict(&self) -> Option<&[(&'a [u8], Value<'a>)]> {
        match &self.kind {
            Kind::Dict(d) => Some(d),
            _ => None,
        }
    }

    /// The value under `key`, in a dictionary.
    pub fn get(&self, key: &str) -> Option<&Value<'a>> {
        self.dict()?.iter().find(|(k, _)| *k == key.as_bytes()).map(|(_, v)| v)
    }
}

/// Read one complete document: exactly one value and nothing after it.
pub fn decode(buf: &[u8], limits: Limits) -> Result<Value<'_>, Error> {
    let mut r = Reader { buf, pos: 0, values: 0, limits };
    let v = r.value(0)?;
    if r.pos != buf.len() {
        return Err(Error::TrailingData);
    }
    Ok(v)
}

/// Read the first value of `buf` and say where it ends; what follows is the
/// caller's (a peer's metadata message carries raw bytes after its header).
pub fn decode_prefix(buf: &[u8], limits: Limits) -> Result<(Value<'_>, usize), Error> {
    let mut r = Reader { buf, pos: 0, values: 0, limits };
    let v = r.value(0)?;
    Ok((v, r.pos))
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    values: usize,
    limits: Limits,
}

impl<'a> Reader<'a> {
    fn peek(&self) -> Result<u8, Error> {
        self.buf.get(self.pos).copied().ok_or(Error::Truncated)
    }

    fn value(&mut self, depth: usize) -> Result<Value<'a>, Error> {
        if depth > self.limits.max_depth {
            return Err(Error::TooDeep);
        }
        self.values += 1;
        if self.values > self.limits.max_values {
            return Err(Error::TooManyValues);
        }
        let start = self.pos;
        let kind = match self.peek()? {
            b'i' => {
                self.pos += 1;
                let end = self.find(b'e')?;
                let i = parse_int(&self.buf[self.pos..end])?;
                self.pos = end + 1;
                Kind::Int(i)
            }
            b'0'..=b'9' => Kind::Bytes(self.bytes()?),
            b'l' => {
                self.pos += 1;
                let mut items = Vec::new();
                while self.peek()? != b'e' {
                    items.push(self.value(depth + 1)?);
                }
                self.pos += 1;
                Kind::List(items)
            }
            b'd' => {
                self.pos += 1;
                let mut items: Vec<(&'a [u8], Value<'a>)> = Vec::new();
                // Not a sorted-order check: real torrents with unsorted keys
                // exist and the engine reads them. Duplicates are refused.
                let mut seen: std::collections::HashSet<&'a [u8]> = std::collections::HashSet::new();
                while self.peek()? != b'e' {
                    if !self.peek()?.is_ascii_digit() {
                        return Err(Error::Malformed);
                    }
                    let key = self.bytes()?;
                    if !seen.insert(key) {
                        return Err(Error::DuplicateKey);
                    }
                    let v = self.value(depth + 1)?;
                    items.push((key, v));
                }
                self.pos += 1;
                Kind::Dict(items)
            }
            _ => return Err(Error::Malformed),
        };
        Ok(Value { kind, span: start..self.pos })
    }

    fn bytes(&mut self) -> Result<&'a [u8], Error> {
        let colon = self.find(b':')?;
        let digits = &self.buf[self.pos..colon];
        if digits.is_empty() || digits.len() > 19 || (digits.len() > 1 && digits[0] == b'0') || !digits.iter().all(u8::is_ascii_digit) {
            return Err(Error::Malformed);
        }
        let len: usize = std::str::from_utf8(digits).map_err(|_| Error::Malformed)?.parse().map_err(|_| Error::Malformed)?;
        let start = colon + 1;
        let end = start.checked_add(len).ok_or(Error::Malformed)?;
        if end > self.buf.len() {
            return Err(Error::Truncated);
        }
        self.pos = end;
        Ok(&self.buf[start..end])
    }

    fn find(&self, byte: u8) -> Result<usize, Error> {
        // Bounded: an integer or a length is at most 20 characters.
        let window = &self.buf[self.pos..self.buf.len().min(self.pos + 22)];
        match window.iter().position(|b| *b == byte) {
            Some(i) => Ok(self.pos + i),
            None if self.buf.len() <= self.pos + 22 => Err(Error::Truncated),
            None => Err(Error::Malformed),
        }
    }
}

fn parse_int(digits: &[u8]) -> Result<i64, Error> {
    let (neg, body) = match digits.first() {
        Some(b'-') => (true, &digits[1..]),
        _ => (false, digits),
    };
    let canonical = !body.is_empty()
        && body.iter().all(u8::is_ascii_digit)
        && !(body.len() > 1 && body[0] == b'0')
        && !(neg && body == b"0");
    if !canonical {
        return Err(Error::BadInteger);
    }
    std::str::from_utf8(digits).ok().and_then(|s| s.parse::<i64>().ok()).ok_or(Error::BadInteger)
}

/// Writing, for the few documents VoltGet makes itself.
pub mod write {
    pub fn bytes(out: &mut Vec<u8>, b: &[u8]) {
        out.extend_from_slice(b.len().to_string().as_bytes());
        out.push(b':');
        out.extend_from_slice(b);
    }

    pub fn int(out: &mut Vec<u8>, i: i64) {
        out.push(b'i');
        out.extend_from_slice(i.to_string().as_bytes());
        out.push(b'e');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Result<Value<'_>, Error> {
        decode(s.as_bytes(), Limits::default())
    }

    #[test]
    fn values_are_read_with_where_they_lie() {
        let v = d("d3:cow3:moo4:spaml1:ai-3eee").unwrap();
        assert_eq!(v.get("cow").unwrap().str(), Some("moo"));
        let spam = v.get("spam").unwrap();
        assert_eq!(spam.list().unwrap()[1].int(), Some(-3));
        assert_eq!(&"d3:cow3:moo4:spaml1:ai-3eee"[spam.span.clone()], "l1:ai-3ee");
        assert_eq!(v.span, 0..27);
    }

    #[test]
    fn only_the_one_valid_spelling_of_a_number_is_accepted() {
        for bad in ["i-0e", "i03e", "ie", "i-e", "i1.5e", "i 1e", "i99999999999999999999e"] {
            assert_eq!(d(bad), Err(Error::BadInteger), "{bad}");
        }
        assert_eq!(d("i0e").unwrap().int(), Some(0));
        assert_eq!(d("i-42e").unwrap().int(), Some(-42));
    }

    #[test]
    fn broken_documents_are_refused_not_guessed() {
        assert_eq!(d(""), Err(Error::Truncated));
        assert_eq!(d("4:abc"), Err(Error::Truncated));
        assert_eq!(d("l"), Err(Error::Truncated));
        assert_eq!(d("x"), Err(Error::Malformed));
        assert_eq!(d("04:abcd"), Err(Error::Malformed));
        assert_eq!(d("di1e1:ae"), Err(Error::Malformed), "a key must be a string");
        assert_eq!(d("d1:a1:b1:a1:ce"), Err(Error::DuplicateKey));
        assert_eq!(d("i1ei2e"), Err(Error::TrailingData));
        assert_eq!(d("99999999999999999999:x"), Err(Error::Malformed));
    }

    #[test]
    fn a_hostile_document_costs_a_bounded_amount() {
        let deep = "l".repeat(100_000);
        assert_eq!(d(&deep), Err(Error::TooDeep));
        let many = format!("l{}e", "i1e".repeat(50));
        assert_eq!(decode(many.as_bytes(), Limits { max_depth: 64, max_values: 10 }), Err(Error::TooManyValues));
    }

    #[test]
    fn a_prefix_says_where_it_ends() {
        let (v, end) = decode_prefix(b"d1:ai1eeRAW", Limits::default()).unwrap();
        assert_eq!(v.get("a").unwrap().int(), Some(1));
        assert_eq!(end, 8);
    }
}
