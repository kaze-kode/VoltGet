// SPDX-License-Identifier: AGPL-3.0-only
//! Metalink: a document that says what a file is (its name, size and
//! digests) and every address it can be fetched from.
//!
//! Both forms in use are read: Metalink 4 (RFC 5854, `.meta4`,
//! `urn:ietf:params:xml:ns:metalink`) and Metalink 3 (`.metalink`,
//! `http://www.metalinker.org/`). Read like every other document VoltGet is
//! handed by a server: bounded ([`MAX_DOCUMENT`], the XML tree's own limits,
//! [`MAX_FILES`] files, [`MAX_URLS`] addresses a file), no DOCTYPE, names
//! reduced to a plain file name, only `http`, `https`, `ftp` and `ftps`
//! addresses kept. What it says is not trusted beyond that: each address is
//! still probed like any mirror, and the digest is what the finished file is
//! checked against (`docs/SOURCES.md`).

use url::Url;

use crate::error::{malformed, too_large, MediaError};
use crate::limits::Limits;
use crate::xml::{self, Node};

/// The most of a Metalink document read.
pub const MAX_DOCUMENT: usize = 1024 * 1024;
/// Files kept from one document.
pub const MAX_FILES: usize = 1000;
/// Addresses kept for one file.
pub const MAX_URLS: usize = 64;

/// A digest a Metalink states for the whole file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Digest {
    /// MD5: catches a damaged transfer, nothing more.
    Md5,
    /// SHA-256.
    Sha256,
    /// SHA-512.
    Sha512,
}

/// One address of a file. `priority`: lower is preferred (Metalink 4's
/// `priority`; Metalink 3's `preference` 100..0 mapped onto 1..101).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    /// `http`, `https`, `ftp` or `ftps`.
    pub url: Url,
    /// Lower is preferred.
    pub priority: u32,
}

/// One file a Metalink describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetalinkFile {
    /// A plain file name: any directories the document names are dropped.
    pub name: String,
    /// Its size in bytes, when stated.
    pub size: Option<u64>,
    /// Every digest it states that VoltGet can check, strongest first.
    pub digests: Vec<(Digest, String)>,
    /// Best first.
    pub addresses: Vec<Address>,
}

impl MetalinkFile {
    /// The strongest digest stated.
    pub fn best_digest(&self) -> Option<&(Digest, String)> {
        self.digests.first()
    }
}

/// Parse a Metalink 3 or 4 document. Files with no usable address or no safe
/// name are left out; a document with none left is an error.
pub fn parse_metalink(text: &str) -> Result<Vec<MetalinkFile>, MediaError> {
    if text.len() > MAX_DOCUMENT {
        return Err(too_large(format!("a Metalink document larger than {MAX_DOCUMENT} bytes")));
    }
    let root = xml::parse(text, &Limits::default())?;
    if root.name != "metalink" {
        return Err(malformed("not a Metalink document"));
    }
    // Metalink 4 puts <file> under the root; Metalink 3 under <files>.
    let files: Vec<&Node> = root
        .children_named("file")
        .chain(root.children_named("files").flat_map(|f| f.children_named("file")))
        .collect();
    if files.len() > MAX_FILES {
        return Err(too_large(format!("more than {MAX_FILES} files in one Metalink")));
    }
    let out: Vec<MetalinkFile> = files.into_iter().filter_map(file).collect();
    if out.is_empty() {
        return Err(malformed("the Metalink names no file VoltGet can fetch"));
    }
    Ok(out)
}

fn file(node: &Node) -> Option<MetalinkFile> {
    let name = safe_name(node.attr("name")?)?;
    let size = node.child("size").and_then(|s| s.text.trim().parse::<u64>().ok());

    // Metalink 4: <hash type="sha-256">; Metalink 3: <verification><hash type="sha256">.
    let hashes = node.children_named("hash").chain(node.children_named("verification").flat_map(|v| v.children_named("hash")));
    let mut digests: Vec<(Digest, String)> = Vec::new();
    for h in hashes {
        let kind = match h.attr("type").map(|t| t.trim().to_ascii_lowercase().replace('-', "")) {
            Some(t) if t == "sha512" => Digest::Sha512,
            Some(t) if t == "sha256" => Digest::Sha256,
            Some(t) if t == "md5" => Digest::Md5,
            _ => continue,
        };
        let value = h.text.trim().to_ascii_lowercase();
        let len = match kind {
            Digest::Sha512 => 128,
            Digest::Sha256 => 64,
            Digest::Md5 => 32,
        };
        if value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit()) && !digests.iter().any(|(k, _)| *k == kind) {
            digests.push((kind, value));
        }
    }
    digests.sort_by_key(|d| std::cmp::Reverse(d.0));

    // Metalink 4: <url priority="1">; Metalink 3: <resources><url preference="100">.
    let urls = node.children_named("url").chain(node.children_named("resources").flat_map(|r| r.children_named("url")));
    let mut addresses: Vec<Address> = Vec::new();
    for u in urls {
        let Ok(url) = Url::parse(u.text.trim()) else { continue };
        if !matches!(url.scheme(), "http" | "https" | "ftp" | "ftps") || url.host_str().is_none_or(str::is_empty) {
            continue;
        }
        let priority = match (u.attr("priority"), u.attr("preference")) {
            (Some(p), _) => p.trim().parse::<u32>().ok().filter(|p| (1..=999_999).contains(p)).unwrap_or(999_999),
            (None, Some(p)) => p.trim().parse::<u32>().ok().map(|p| 101 - p.min(100)).unwrap_or(999_999),
            (None, None) => 999_999,
        };
        if !addresses.iter().any(|a| a.url == url) {
            addresses.push(Address { url, priority });
        }
        if addresses.len() >= MAX_URLS {
            break;
        }
    }
    // Best first; between equals, HTTPS before anything else, then the
    // document's own order (a stable sort).
    addresses.sort_by_key(|a| (a.priority, a.url.scheme() != "https"));
    if addresses.is_empty() {
        return None;
    }
    Some(MetalinkFile { name, size, digests, addresses })
}

/// The last component of a document's name, if it is a name a file may have:
/// not empty, not `.` or `..`, no control characters, at most 255 bytes.
fn safe_name(raw: &str) -> Option<String> {
    let last = raw.trim().rsplit(['/', '\\']).next()?.trim();
    let ok = !last.is_empty()
        && last != "."
        && last != ".."
        && last.len() <= 255
        && !last.chars().any(|c| c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'));
    ok.then(|| last.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const V4: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <published>2026-09-01T12:00:00Z</published>
  <file name="dist/voltget-test.iso">
    <size>14471447</size>
    <hash type="md5">0123456789abcdef0123456789ABCDEF</hash>
    <hash type="sha-256">3d6e5f0a9b0d4c1e8f2a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f0a9b8c7d6e</hash>
    <url location="de" priority="2">http://mirror-b.example/voltget-test.iso</url>
    <url location="fr" priority="1">https://mirror-a.example/voltget-test.iso</url>
    <url priority="1">ftp://mirror-c.example/pub/voltget-test.iso</url>
    <url priority="3">javascript:alert(1)</url>
    <url priority="3">file:///c:/windows/win.ini</url>
    <metaurl mediatype="torrent" priority="1">https://mirror-a.example/voltget-test.torrent</metaurl>
  </file>
</metalink>"#;

    #[test]
    fn a_metalink_4_file_has_its_name_size_digest_and_addresses_best_first() {
        let files = parse_metalink(V4).unwrap();
        assert_eq!(files.len(), 1);
        let f = &files[0];
        assert_eq!(f.name, "voltget-test.iso", "directories are dropped");
        assert_eq!(f.size, Some(14_471_447));
        assert_eq!(f.best_digest().map(|d| d.0), Some(Digest::Sha256));
        assert_eq!(f.digests.len(), 2);
        let urls: Vec<&str> = f.addresses.iter().map(|a| a.url.as_str()).collect();
        assert_eq!(urls, ["https://mirror-a.example/voltget-test.iso", "ftp://mirror-c.example/pub/voltget-test.iso", "http://mirror-b.example/voltget-test.iso"]);
    }

    #[test]
    fn a_metalink_3_document_is_read_too() {
        let v3 = r#"<?xml version="1.0"?>
<metalink version="3.0" xmlns="http://www.metalinker.org/">
  <files>
    <file name="tool.zip">
      <size>2048</size>
      <verification><hash type="sha512">ab"#.to_string()
            + &"cd".repeat(63)
            + r#"</hash></verification>
      <resources>
        <url type="http" preference="10">http://slow.example/tool.zip</url>
        <url type="http" preference="100">https://fast.example/tool.zip</url>
      </resources>
    </file>
  </files>
</metalink>"#;
        let files = parse_metalink(&v3).unwrap();
        assert_eq!(files[0].name, "tool.zip");
        assert_eq!(files[0].best_digest().map(|d| d.0), Some(Digest::Sha512));
        assert_eq!(files[0].addresses[0].url.as_str(), "https://fast.example/tool.zip");
    }

    #[test]
    fn hostile_or_useless_documents_are_refused() {
        // A DOCTYPE (entity expansion) is never read.
        let bomb = r#"<?xml version="1.0"?><!DOCTYPE m [<!ENTITY a "aaaa">]><metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="a"><url>https://x.example/a</url></file></metalink>"#;
        assert!(parse_metalink(bomb).is_err());
        // Too large to read at all.
        assert!(parse_metalink(&" ".repeat(MAX_DOCUMENT + 1)).is_err());
        // Not a Metalink.
        assert!(parse_metalink("<rss><channel/></rss>").is_err());
        // Names that are not names, and files with no fetchable address.
        let bad = r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink">
            <file name=".."><url>https://x.example/a</url></file>
            <file name="a|b.bin"><url>https://x.example/a</url></file>
            <file name="ok.bin"><url>file:///etc/passwd</url></file>
        </metalink>"#;
        assert!(parse_metalink(bad).is_err());
        // A digest of the wrong length is not a digest.
        let short = r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="a.bin"><hash type="sha-256">abcd</hash><url>https://x.example/a.bin</url></file></metalink>"#;
        assert!(parse_metalink(short).unwrap()[0].digests.is_empty());
        // Many addresses: at most MAX_URLS kept.
        let many = format!(
            r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="a.bin">{}</file></metalink>"#,
            (0..200).map(|i| format!("<url>https://m{i}.example/a.bin</url>")).collect::<String>()
        );
        assert_eq!(parse_metalink(&many).unwrap()[0].addresses.len(), MAX_URLS);
    }
}
