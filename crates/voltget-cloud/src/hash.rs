// SPDX-License-Identifier: AGPL-3.0-only
//! The checksums providers keep for a file, computed for the local copy so
//! the two can be compared.
//!
//! * **QuickXorHash** (OneDrive): Microsoft's published algorithm, a
//!   160-bit XOR of the bytes, each shifted 11 bits further than the last,
//!   with the length XORed into the end. Ported from Microsoft's reference
//!   implementation; checked against published test vectors.
//! * **Dropbox content hash**: SHA-256 of the concatenated SHA-256 digests of
//!   each 4 MiB block.
//! * **SHA-256** of the whole file (Google Drive's `sha256Checksum`,
//!   MediaFire's `hash`).
//! * **SHA-1** of the whole file (Box's `sha1`, pCloud's `checksumfile`), and
//!   of each part of a Box upload session. SHA-1 here is a provider's
//!   identity check of what it stored, not a security property; it is
//!   implemented in this module (FIPS 180-4) and checked against the
//!   standard's own test vectors.

use std::path::Path;

use base64::Engine as _;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

const QX_WIDTH: usize = 160;
const QX_SHIFT: usize = 11;
const QX_CELLS: usize = (QX_WIDTH - 1) / 64 + 1;
const QX_LAST_CELL_BITS: usize = QX_WIDTH - (QX_CELLS - 1) * 64;

/// Microsoft's QuickXorHash.
#[derive(Debug, Clone, Default)]
pub struct QuickXor {
    data: [u64; QX_CELLS],
    length: u64,
    shift: usize,
}

impl QuickXor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, bytes: &[u8]) {
        let size = bytes.len();
        let mut index = self.shift / 64;
        let mut offset = self.shift % 64;
        for i in 0..size.min(QX_WIDTH) {
            let last = index == QX_CELLS - 1;
            let bits = if last { QX_LAST_CELL_BITS } else { 64 };
            if offset + 8 <= bits {
                let mut j = i;
                while j < size {
                    self.data[index] ^= (bytes[j] as u64) << offset;
                    j += QX_WIDTH;
                }
            } else {
                let next = if last { 0 } else { index + 1 };
                let low = bits - offset;
                let mut x = 0u8;
                let mut j = i;
                while j < size {
                    x ^= bytes[j];
                    j += QX_WIDTH;
                }
                self.data[index] ^= (x as u64) << offset;
                self.data[next] ^= (x as u64) >> low;
            }
            offset += QX_SHIFT;
            while offset >= bits {
                index = if last { 0 } else { index + 1 };
                offset -= bits;
            }
        }
        self.shift = (self.shift + QX_SHIFT * (size % QX_WIDTH)) % QX_WIDTH;
        self.length = self.length.wrapping_add(size as u64);
    }

    /// The 20-byte hash, base64 as OneDrive reports it.
    pub fn finish(&self) -> String {
        let mut out = [0u8; QX_WIDTH / 8];
        for (i, cell) in self.data.iter().enumerate().take(QX_CELLS - 1) {
            out[i * 8..i * 8 + 8].copy_from_slice(&cell.to_le_bytes());
        }
        let last_at = (QX_CELLS - 1) * 8;
        let tail = out.len() - last_at;
        out[last_at..].copy_from_slice(&self.data[QX_CELLS - 1].to_le_bytes()[..tail]);
        let len = self.length.to_le_bytes();
        let at = QX_WIDTH / 8 - len.len();
        for (i, b) in len.iter().enumerate() {
            out[at + i] ^= b;
        }
        base64::engine::general_purpose::STANDARD.encode(out)
    }
}

/// Dropbox's content hash: SHA-256 over the SHA-256 of each 4 MiB block.
#[derive(Debug, Clone, Default)]
pub struct DropboxHash {
    whole: Sha256,
    block: Sha256,
    in_block: usize,
}

const DROPBOX_BLOCK: usize = 4 * 1024 * 1024;

impl DropboxHash {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let take = (DROPBOX_BLOCK - self.in_block).min(bytes.len());
            self.block.update(&bytes[..take]);
            self.in_block += take;
            bytes = &bytes[take..];
            if self.in_block == DROPBOX_BLOCK {
                let done = std::mem::take(&mut self.block).finalize();
                self.whole.update(done);
                self.in_block = 0;
            }
        }
    }

    /// Hex, as Dropbox reports it.
    pub fn finish(mut self) -> String {
        if self.in_block > 0 {
            let done = self.block.finalize();
            self.whole.update(done);
        }
        hex::encode(self.whole.finalize())
    }
}

/// SHA-1 (FIPS 180-4).
#[derive(Debug, Clone)]
pub struct Sha1 {
    h: [u32; 5],
    block: [u8; 64],
    filled: usize,
    len: u64,
}

impl Default for Sha1 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha1 {
    pub fn new() -> Self {
        Self { h: [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0], block: [0; 64], filled: 0, len: 0 }
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        self.len = self.len.wrapping_add(bytes.len() as u64);
        while !bytes.is_empty() {
            let take = (64 - self.filled).min(bytes.len());
            self.block[self.filled..self.filled + take].copy_from_slice(&bytes[..take]);
            self.filled += take;
            bytes = &bytes[take..];
            if self.filled == 64 {
                let block = self.block;
                self.compress(&block);
                self.filled = 0;
            }
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for (i, c) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (h, v) in self.h.iter_mut().zip([a, b, c, d, e]) {
            *h = h.wrapping_add(v);
        }
    }

    /// The 20-byte digest.
    pub fn digest(mut self) -> [u8; 20] {
        let bits = self.len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.filled != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_be_bytes());
        let mut out = [0u8; 20];
        for (i, h) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&h.to_be_bytes());
        }
        out
    }

    /// The digest in lower-case hex (Box's and pCloud's form).
    pub fn hex(self) -> String {
        hex::encode(self.digest())
    }

    /// The digest in base64 (Box's `Digest: sha=` header).
    pub fn base64(self) -> String {
        base64::engine::general_purpose::STANDARD.encode(self.digest())
    }
}

/// SHA-1 of `bytes`.
pub fn sha1(bytes: &[u8]) -> Sha1 {
    let mut h = Sha1::new();
    h.update(bytes);
    h
}

/// SHA-1 of the file at `path`, read once in bounded memory.
pub async fn sha1_file(path: &Path, cancelled: &(dyn Fn() -> bool + Send + Sync)) -> std::io::Result<String> {
    let mut f = tokio::fs::File::open(path).await?;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut h = Sha1::new();
    loop {
        if cancelled() {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.hex())
}

/// Every checksum a provider may ask about, for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHashes {
    pub size: u64,
    pub sha256: String,
    pub quick_xor: String,
    pub dropbox: String,
}

/// Read `path` once and compute them all, in bounded memory. `cancelled` is
/// checked between reads.
pub async fn hash_file(path: &Path, cancelled: &(dyn Fn() -> bool + Send + Sync)) -> std::io::Result<FileHashes> {
    let mut f = tokio::fs::File::open(path).await?;
    let mut buf = vec![0u8; 1024 * 1024];
    let (mut sha, mut qx, mut db) = (Sha256::new(), QuickXor::new(), DropboxHash::new());
    let mut size = 0u64;
    loop {
        if cancelled() {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
        qx.update(&buf[..n]);
        db.update(&buf[..n]);
        size += n as u64;
    }
    Ok(FileHashes { size, sha256: hex::encode(sha.finalize()), quick_xor: qx.finish(), dropbox: db.finish() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qx(bytes: &[u8]) -> String {
        let mut h = QuickXor::new();
        h.update(bytes);
        h.finish()
    }

    #[test]
    fn quick_xor_matches_published_vectors() {
        assert_eq!(qx(b""), "AAAAAAAAAAAAAAAAAAAAAAAAAAA=");
        assert_eq!(qx(&[0x4a]), "SgAAAAAAAAAAAAAAAQAAAAAAAAA=");
        assert_eq!(qx(&[0xb5, 0xb4]), "taAFAAAAAAAAAAAAAgAAAAAAAAA=");
    }

    #[test]
    fn quick_xor_is_the_same_however_the_bytes_arrive() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        let whole = qx(&data);
        for split in [1, 7, 159, 160, 161, 333, 4096] {
            let mut h = QuickXor::new();
            for chunk in data.chunks(split) {
                h.update(chunk);
            }
            assert_eq!(h.finish(), whole, "split {split}");
        }
    }

    #[test]
    fn sha1_matches_the_standards_vectors() {
        // FIPS 180-2 Appendix A and the NIST examples.
        assert_eq!(sha1(b"").hex(), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1(b"abc").hex(), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq").hex(), "84983e441c3bd26ebaae4aa1f95129e5e54670f1");
        let mut million = Sha1::new();
        for _ in 0..1000 {
            million.update(&[b'a'; 1000]);
        }
        assert_eq!(million.hex(), "34aa973cd4c4daa4f61eeb2bdbad27316534016f");
        assert_eq!(sha1(b"abc").base64(), "qZk+NkcGgWq6PiVxeFDCbJzQ2J0=");
    }

    #[test]
    fn sha1_is_the_same_however_the_bytes_arrive() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        let whole = sha1(&data).hex();
        for split in [1, 55, 56, 63, 64, 65, 1000] {
            let mut h = Sha1::new();
            for c in data.chunks(split) {
                h.update(c);
            }
            assert_eq!(h.hex(), whole, "split {split}");
        }
    }

    #[test]
    fn dropbox_hash_is_per_block() {
        // One block: SHA-256 of the block's SHA-256.
        let small = b"hello";
        let expect = hex::encode(Sha256::digest(Sha256::digest(small)));
        let mut h = DropboxHash::new();
        h.update(small);
        assert_eq!(h.finish(), expect);
        // Two blocks, fed in odd pieces.
        let big: Vec<u8> = (0..DROPBOX_BLOCK + 10).map(|i| (i % 251) as u8).collect();
        let mut both = Sha256::new();
        both.update(Sha256::digest(&big[..DROPBOX_BLOCK]));
        both.update(Sha256::digest(&big[DROPBOX_BLOCK..]));
        let mut h = DropboxHash::new();
        for c in big.chunks(1_000_003) {
            h.update(c);
        }
        assert_eq!(h.finish(), hex::encode(both.finalize()));
    }
}
