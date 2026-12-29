// SPDX-License-Identifier: AGPL-3.0-only
//! woff2ttf — turn the fontsource Inter Variable WOFF2 files that the WebView2
//! renderer ships into TrueType files the Slint software renderer can load.
//!
//! WOFF2 (W3C, 2018): brotli-compressed tables, with the `glyf`/`loca` and
//! `hmtx` transforms reversed here. Optionally:
//!   --family NAME     rename the family (name IDs 1, 4, 6, 16), so each
//!                     unicode-range subset can be its own fallback family;
//!   --freeze f1,f2    apply GSUB single substitutions of these features to
//!                     the cmap (what CSS `font-feature-settings` does at run
//!                     time; Slint has no font-feature property);
//!   --line-height F   make a line F em tall, the extra split evenly above and
//!                     below (CSS `line-height` with its half-leading, for a
//!                     whole window; Slint spaces lines by the font's ascent
//!                     and descent). The glyphs' centre stays.
//!
//! usage: woff2ttf IN.woff2 OUT.ttf [--family NAME] [--freeze cv11,ss01] [--line-height 1.4]

use std::collections::BTreeMap;
use std::io::Read;

const TAGS: [&[u8; 4]; 63] = [
    b"cmap", b"head", b"hhea", b"hmtx", b"maxp", b"name", b"OS/2", b"post", b"cvt ", b"fpgm", b"glyf", b"loca", b"prep", b"CFF ",
    b"VORG", b"EBDT", b"EBLC", b"gasp", b"hdmx", b"kern", b"LTSH", b"PCLT", b"VDMX", b"vhea", b"vmtx", b"BASE", b"GDEF", b"GPOS",
    b"GSUB", b"EBSC", b"JSTF", b"MATH", b"CBDT", b"CBLC", b"COLR", b"CPAL", b"SVG ", b"sbix", b"acnt", b"avar", b"bdat", b"bloc",
    b"bsln", b"cvar", b"fdsc", b"feat", b"fmtx", b"fvar", b"gvar", b"hsty", b"just", b"lcar", b"mort", b"morx", b"opbd", b"prop",
    b"trak", b"Zapf", b"Silf", b"Glat", b"Gloc", b"Feat", b"Sill",
];

struct R<'a> {
    d: &'a [u8],
    p: usize,
}
impl<'a> R<'a> {
    fn new(d: &'a [u8]) -> Self {
        R { d, p: 0 }
    }
    fn u8(&mut self) -> u8 {
        let v = self.d[self.p];
        self.p += 1;
        v
    }
    fn u16(&mut self) -> u16 {
        let v = u16::from_be_bytes([self.d[self.p], self.d[self.p + 1]]);
        self.p += 2;
        v
    }
    fn i16(&mut self) -> i16 {
        self.u16() as i16
    }
    fn u32(&mut self) -> u32 {
        let v = u32::from_be_bytes(self.d[self.p..self.p + 4].try_into().unwrap());
        self.p += 4;
        v
    }
    fn base128(&mut self) -> u32 {
        let mut acc: u32 = 0;
        for _ in 0..5 {
            let b = self.u8();
            acc = (acc << 7) | (b & 0x7f) as u32;
            if b & 0x80 == 0 {
                return acc;
            }
        }
        panic!("bad UIntBase128")
    }
    fn u255(&mut self) -> u16 {
        match self.u8() {
            253 => self.u16(),
            255 => self.u8() as u16 + 253,
            254 => self.u8() as u16 + 506,
            c => c as u16,
        }
    }
    fn bytes(&mut self, n: usize) -> &'a [u8] {
        let s = &self.d[self.p..self.p + n];
        self.p += n;
        s
    }
}

fn be16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_be_bytes());
}
fn be32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_be_bytes());
}

struct Entry {
    tag: [u8; 4],
    orig: usize,
    data_len: usize,
    transformed: bool,
}

fn with_sign(flag: u8, v: i32) -> i32 {
    if flag & 1 != 0 {
        v
    } else {
        -v
    }
}

/// The glyf transform reversed: (glyf, loca, per-glyph xMin for hmtx).
fn untransform_glyf(t: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<i16>, u16) {
    let mut h = R::new(t);
    let _reserved = h.u16();
    let option_flags = h.u16();
    let num_glyphs = h.u16() as usize;
    let index_format = h.u16();
    let sizes: Vec<usize> = (0..7).map(|_| h.u32() as usize).collect();
    let mut off = h.p;
    let mut take = |n: usize| {
        let s = &t[off..off + n];
        off += n;
        s
    };
    let n_contour = take(sizes[0]);
    let n_points = take(sizes[1]);
    let flags = take(sizes[2]);
    let glyphs = take(sizes[3]);
    let composite = take(sizes[4]);
    let bbox_all = take(sizes[5]);
    let instructions = take(sizes[6]);
    let overlap = if option_flags & 1 != 0 { Some(take((num_glyphs + 7) / 8)) } else { None };
    let bitmap_len = 4 * ((num_glyphs + 31) / 32);
    let (bbox_bitmap, bbox_data) = bbox_all.split_at(bitmap_len);
    let (mut nc, mut np, mut fl, mut gl, mut co, mut bb, mut ins) =
        (R::new(n_contour), R::new(n_points), R::new(flags), R::new(glyphs), R::new(composite), R::new(bbox_data), R::new(instructions));
    let mut glyf = Vec::new();
    let mut offsets = Vec::with_capacity(num_glyphs + 1);
    let mut xmins = vec![0i16; num_glyphs];
    for i in 0..num_glyphs {
        offsets.push(glyf.len());
        let has_bbox = bbox_bitmap[i >> 3] & (0x80 >> (i & 7)) != 0;
        let contours = nc.i16();
        if contours == 0 {
            continue;
        }
        let mut out = Vec::new();
        if contours < 0 {
            // composite: copy the component records, then the instructions if any
            let start = co.p;
            let mut have_instr = false;
            loop {
                let f = co.u16();
                co.u16();
                co.p += if f & 0x0001 != 0 { 4 } else { 2 };
                co.p += if f & 0x0008 != 0 {
                    2
                } else if f & 0x0040 != 0 {
                    4
                } else if f & 0x0080 != 0 {
                    8
                } else {
                    0
                };
                if f & 0x0100 != 0 {
                    have_instr = true;
                }
                if f & 0x0020 == 0 {
                    break;
                }
            }
            let comp = &composite[start..co.p];
            let b: Vec<i16> = (0..4).map(|_| bb.i16()).collect();
            xmins[i] = b[0];
            be16(&mut out, contours as u16);
            for v in &b {
                be16(&mut out, *v as u16);
            }
            out.extend_from_slice(comp);
            if have_instr {
                let n = gl.u255() as usize;
                be16(&mut out, n as u16);
                out.extend_from_slice(ins.bytes(n));
            }
        } else {
            let ends: Vec<u16> = {
                let mut acc = 0u32;
                (0..contours)
                    .map(|_| {
                        acc += np.u255() as u32;
                        (acc - 1) as u16
                    })
                    .collect()
            };
            let total = ends.last().map(|e| *e as usize + 1).unwrap_or(0);
            let (mut x, mut y) = (0i32, 0i32);
            let mut pts = Vec::with_capacity(total);
            for _ in 0..total {
                let f = fl.u8();
                let on = f & 0x80 == 0;
                let f = f & 0x7f;
                let (dx, dy) = if f < 10 {
                    (0, with_sign(f, (((f & 14) as i32) << 7) + gl.u8() as i32))
                } else if f < 20 {
                    (with_sign(f, ((((f - 10) & 14) as i32) << 7) + gl.u8() as i32), 0)
                } else if f < 84 {
                    let b0 = (f - 20) as i32;
                    let b1 = gl.u8() as i32;
                    (with_sign(f, 1 + (b0 & 0x30) + (b1 >> 4)), with_sign(f >> 1, 1 + ((b0 & 0x0c) << 2) + (b1 & 0x0f)))
                } else if f < 120 {
                    let b0 = (f - 84) as i32;
                    let (d0, d1) = (gl.u8() as i32, gl.u8() as i32);
                    (with_sign(f, 1 + ((b0 / 12) << 8) + d0), with_sign(f >> 1, 1 + (((b0 % 12) >> 2) << 8) + d1))
                } else if f < 124 {
                    let (d0, d1, d2) = (gl.u8() as i32, gl.u8() as i32, gl.u8() as i32);
                    (with_sign(f, (d0 << 4) + (d1 >> 4)), with_sign(f >> 1, ((d1 & 0x0f) << 8) + d2))
                } else {
                    let (d0, d1, d2, d3) = (gl.u8() as i32, gl.u8() as i32, gl.u8() as i32, gl.u8() as i32);
                    (with_sign(f, (d0 << 8) + d1), with_sign(f >> 1, (d2 << 8) + d3))
                };
                x += dx;
                y += dy;
                pts.push((x, y, on));
            }
            let n_instr = gl.u255() as usize;
            let b: [i16; 4] = if has_bbox {
                [bb.i16(), bb.i16(), bb.i16(), bb.i16()]
            } else {
                let xs = pts.iter().map(|p| p.0);
                let ys = pts.iter().map(|p| p.1);
                [xs.clone().min().unwrap_or(0) as i16, ys.clone().min().unwrap_or(0) as i16, xs.max().unwrap_or(0) as i16, ys.max().unwrap_or(0) as i16]
            };
            xmins[i] = b[0];
            be16(&mut out, contours as u16);
            for v in b {
                be16(&mut out, v as u16);
            }
            for e in &ends {
                be16(&mut out, *e);
            }
            be16(&mut out, n_instr as u16);
            out.extend_from_slice(ins.bytes(n_instr));
            // flags (one per point, no repeats), then x and y as words
            let overlap_first = overlap.is_some_and(|o| o[i >> 3] & (0x80 >> (i & 7)) != 0);
            for (k, p) in pts.iter().enumerate() {
                let mut f = if p.2 { 1u8 } else { 0 };
                if k == 0 && overlap_first {
                    f |= 0x40;
                }
                out.push(f);
            }
            let (mut px, mut py) = (0i32, 0i32);
            let mut ys = Vec::new();
            for p in &pts {
                be16(&mut out, (p.0 - px) as i16 as u16);
                be16(&mut ys, (p.1 - py) as i16 as u16);
                px = p.0;
                py = p.1;
            }
            out.extend_from_slice(&ys);
        }
        glyf.extend_from_slice(&out);
        while glyf.len() % 4 != 0 {
            glyf.push(0);
        }
    }
    offsets.push(glyf.len());
    let mut loca = Vec::new();
    for o in &offsets {
        if index_format == 0 {
            be16(&mut loca, (*o / 2) as u16);
        } else {
            be32(&mut loca, *o as u32);
        }
    }
    (glyf, loca, xmins, index_format)
}

fn untransform_hmtx(t: &[u8], num_glyphs: usize, num_hmetrics: usize, xmins: &[i16]) -> Vec<u8> {
    let mut r = R::new(t);
    let flags = r.u8();
    let adv: Vec<u16> = (0..num_hmetrics).map(|_| r.u16()).collect();
    let lsb: Vec<i16> = (0..num_hmetrics).map(|i| if flags & 1 == 0 { r.i16() } else { xmins[i] }).collect();
    let mono: Vec<i16> = (num_hmetrics..num_glyphs).map(|i| if flags & 2 == 0 { r.i16() } else { xmins[i] }).collect();
    let mut out = Vec::new();
    for i in 0..num_hmetrics {
        be16(&mut out, adv[i]);
        be16(&mut out, lsb[i] as u16);
    }
    for v in mono {
        be16(&mut out, v as u16);
    }
    out
}

fn checksum(d: &[u8]) -> u32 {
    let mut s: u32 = 0;
    for c in d.chunks(4) {
        let mut b = [0u8; 4];
        b[..c.len()].copy_from_slice(c);
        s = s.wrapping_add(u32::from_be_bytes(b));
    }
    s
}

fn utf16be(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_be_bytes()).collect()
}

/// Rename the family in the name table (IDs 1, 16 → NAME; 4, 6 → NAME/NAME-…).
fn rename(name: &[u8], family: &str) -> Vec<u8> {
    let mut r = R::new(name);
    let _fmt = r.u16();
    let count = r.u16() as usize;
    let str_off = r.u16() as usize;
    let mut recs = Vec::new();
    for _ in 0..count {
        let (pid, eid, lid, nid, len, off) = (r.u16(), r.u16(), r.u16(), r.u16(), r.u16() as usize, r.u16() as usize);
        let raw = name[str_off + off..str_off + off + len].to_vec();
        let new = match nid {
            1 | 16 => Some(family.to_string()),
            4 => Some(family.to_string()),
            6 => Some(family.replace(' ', "")),
            _ => None,
        };
        let data = match (new, pid) {
            (Some(s), 3) | (Some(s), 0) => utf16be(&s),
            (Some(s), 1) => s.into_bytes(),
            _ => raw,
        };
        recs.push((pid, eid, lid, nid, data));
    }
    let mut out = Vec::new();
    be16(&mut out, 0);
    be16(&mut out, recs.len() as u16);
    be16(&mut out, (6 + 12 * recs.len()) as u16);
    let mut strings = Vec::new();
    for (pid, eid, lid, nid, d) in &recs {
        for v in [*pid, *eid, *lid, *nid, d.len() as u16, strings.len() as u16] {
            be16(&mut out, v);
        }
        strings.extend_from_slice(d);
    }
    out.extend_from_slice(&strings);
    out
}

fn coverage(t: &[u8], at: usize) -> Vec<u16> {
    let mut r = R::new(t);
    r.p = at;
    match r.u16() {
        1 => {
            let n = r.u16();
            (0..n).map(|_| r.u16()).collect()
        }
        2 => {
            let n = r.u16();
            let mut v = Vec::new();
            for _ in 0..n {
                let (s, e, _) = (r.u16(), r.u16(), r.u16());
                v.extend(s..=e);
            }
            v
        }
        _ => vec![],
    }
}

/// GSUB single substitutions of `features` (lookup type 1, or 7 wrapping 1).
fn feature_map(gsub: &[u8], features: &[&str]) -> BTreeMap<u16, u16> {
    let mut map = BTreeMap::new();
    let mut r = R::new(gsub);
    r.p = 6;
    let feature_list = r.u16() as usize;
    let lookup_list = r.u16() as usize;
    let mut fr = R::new(gsub);
    fr.p = feature_list;
    let n = fr.u16();
    let mut lookups = Vec::new();
    for _ in 0..n {
        let tag = std::str::from_utf8(fr.bytes(4)).unwrap_or("").to_string();
        let off = fr.u16() as usize;
        if features.contains(&tag.as_str()) {
            let mut f = R::new(gsub);
            f.p = feature_list + off + 2;
            let c = f.u16();
            for _ in 0..c {
                lookups.push(f.u16() as usize);
            }
        }
    }
    let mut lr = R::new(gsub);
    lr.p = lookup_list;
    let nl = lr.u16() as usize;
    let offs: Vec<usize> = (0..nl).map(|_| lr.u16() as usize).collect();
    for li in lookups {
        let base = lookup_list + offs[li];
        let mut l = R::new(gsub);
        l.p = base;
        let ty = l.u16();
        let _flag = l.u16();
        let ns = l.u16();
        let subs: Vec<usize> = (0..ns).map(|_| base + l.u16() as usize).collect();
        for mut s in subs {
            let mut t = ty;
            if t == 7 {
                let mut e = R::new(gsub);
                e.p = s;
                e.u16();
                t = e.u16();
                s += e.u32() as usize;
            }
            if t != 1 {
                continue;
            }
            let mut st = R::new(gsub);
            st.p = s;
            let fmt = st.u16();
            let cov = coverage(gsub, s + st.u16() as usize);
            if fmt == 1 {
                let delta = st.i16();
                for g in cov {
                    map.insert(g, (g as i32 + delta as i32) as u16);
                }
            } else {
                let n = st.u16();
                let subst: Vec<u16> = (0..n).map(|_| st.u16()).collect();
                for (g, s) in cov.into_iter().zip(subst) {
                    map.insert(g, s);
                }
            }
        }
    }
    map
}

/// Read every (codepoint → glyph) mapping from cmap format 4 / 12 subtables.
fn read_cmap(cmap: &[u8]) -> BTreeMap<u32, u16> {
    let mut m = BTreeMap::new();
    let mut r = R::new(cmap);
    r.u16();
    let n = r.u16();
    for _ in 0..n {
        let (_p, _e, off) = (r.u16(), r.u16(), r.u32() as usize);
        let mut s = R::new(cmap);
        s.p = off;
        match s.u16() {
            4 => {
                s.u16();
                s.u16();
                let segx2 = s.u16() as usize;
                s.p += 6;
                let seg = segx2 / 2;
                let ends: Vec<u16> = (0..seg).map(|_| s.u16()).collect();
                s.u16();
                let starts: Vec<u16> = (0..seg).map(|_| s.u16()).collect();
                let deltas: Vec<i16> = (0..seg).map(|_| s.i16()).collect();
                let ro_pos = s.p;
                let ros: Vec<u16> = (0..seg).map(|_| s.u16()).collect();
                for i in 0..seg {
                    for c in starts[i]..=ends[i] {
                        if c == 0xFFFF {
                            break;
                        }
                        let g = if ros[i] == 0 {
                            (c as i32 + deltas[i] as i32) as u16
                        } else {
                            let at = ro_pos + i * 2 + ros[i] as usize + 2 * (c - starts[i]) as usize;
                            let g = u16::from_be_bytes([cmap[at], cmap[at + 1]]);
                            if g == 0 {
                                0
                            } else {
                                (g as i32 + deltas[i] as i32) as u16
                            }
                        };
                        if g != 0 {
                            m.insert(c as u32, g);
                        }
                    }
                }
            }
            12 => {
                s.u16();
                s.u32();
                s.u32();
                let ng = s.u32();
                for _ in 0..ng {
                    let (a, b, g) = (s.u32(), s.u32(), s.u32());
                    for c in a..=b {
                        m.insert(c, (g + c - a) as u16);
                    }
                }
            }
            _ => {}
        }
    }
    m
}

/// A cmap with one format 4 (3,1) and one format 12 (3,10) subtable.
fn write_cmap(m: &BTreeMap<u32, u16>) -> Vec<u8> {
    // format 12: one group per code point run with consecutive glyphs
    let mut groups: Vec<(u32, u32, u32)> = Vec::new();
    for (&c, &g) in m {
        match groups.last_mut() {
            Some(l) if l.1 + 1 == c && l.2 + (c - l.0) == g as u32 => l.1 = c,
            _ => groups.push((c, c, g as u32)),
        }
    }
    let mut f12 = Vec::new();
    be16(&mut f12, 12);
    be16(&mut f12, 0);
    be32(&mut f12, (16 + 12 * groups.len()) as u32);
    be32(&mut f12, 0);
    be32(&mut f12, groups.len() as u32);
    for (a, b, g) in &groups {
        be32(&mut f12, *a);
        be32(&mut f12, *b);
        be32(&mut f12, *g);
    }
    // format 4: one segment per BMP code point run (idDelta form)
    let mut segs: Vec<(u16, u16, i16)> = Vec::new();
    for (&c, &g) in m.iter().filter(|(c, _)| **c < 0xFFFF) {
        let d = (g as i32 - c as i32) as i16;
        match segs.last_mut() {
            Some(l) if l.1 as u32 + 1 == c && l.2 == d => l.1 = c as u16,
            _ => segs.push((c as u16, c as u16, d)),
        }
    }
    segs.push((0xFFFF, 0xFFFF, 1));
    let n = segs.len();
    let mut f4 = Vec::new();
    be16(&mut f4, 4);
    be16(&mut f4, (16 + 8 * n) as u16);
    be16(&mut f4, 0);
    be16(&mut f4, (n * 2) as u16);
    let mut sr = 1;
    let mut es = 0;
    while sr * 2 <= n {
        sr *= 2;
        es += 1;
    }
    be16(&mut f4, (sr * 2) as u16);
    be16(&mut f4, es);
    be16(&mut f4, ((n - sr) * 2) as u16);
    for s in &segs {
        be16(&mut f4, s.1);
    }
    be16(&mut f4, 0);
    for s in &segs {
        be16(&mut f4, s.0);
    }
    for s in &segs {
        be16(&mut f4, s.2 as u16);
    }
    for _ in &segs {
        be16(&mut f4, 0);
    }
    let mut out = Vec::new();
    be16(&mut out, 0);
    be16(&mut out, 2);
    be16(&mut out, 3);
    be16(&mut out, 1);
    be32(&mut out, 20);
    be16(&mut out, 3);
    be16(&mut out, 10);
    be32(&mut out, (20 + f4.len()) as u32);
    out.extend_from_slice(&f4);
    out.extend_from_slice(&f12);
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (input, output) = (&args[1], &args[2]);
    let family = args.iter().position(|a| a == "--family").map(|i| args[i + 1].clone());
    let freeze: Vec<String> = args.iter().position(|a| a == "--freeze").map(|i| args[i + 1].split(',').map(str::to_string).collect()).unwrap_or_default();
    let line_height: Option<f64> = args.iter().position(|a| a == "--line-height").map(|i| args[i + 1].parse().expect("--line-height F"));
    let w = std::fs::read(input).expect("input");
    let mut r = R::new(&w);
    assert_eq!(r.bytes(4), b"wOF2", "not WOFF2");
    let flavor = r.u32();
    let _len = r.u32();
    let num_tables = r.u16() as usize;
    r.u16();
    let _total_sfnt = r.u32();
    let compressed = r.u32() as usize;
    r.p += 4 + 4 * 5;
    let mut entries = Vec::new();
    for _ in 0..num_tables {
        let f = r.u8();
        let tag = if f & 0x3f == 63 { r.bytes(4).try_into().unwrap() } else { *TAGS[(f & 0x3f) as usize] };
        let ver = f >> 6;
        let orig = r.base128() as usize;
        let transformed = if &tag == b"glyf" || &tag == b"loca" { ver == 0 } else { ver != 0 };
        let data_len = if transformed { r.base128() as usize } else { orig };
        entries.push(Entry { tag, orig, data_len, transformed });
    }
    let mut data = Vec::new();
    brotli_decompressor::Decompressor::new(&w[r.p..r.p + compressed], 4096).read_to_end(&mut data).expect("brotli");
    let mut tables: BTreeMap<[u8; 4], Vec<u8>> = BTreeMap::new();
    let mut p = 0;
    let mut glyf_t = None;
    let mut hmtx_t = None;
    for e in &entries {
        let d = data[p..p + e.data_len].to_vec();
        p += e.data_len;
        match (&e.tag, e.transformed) {
            (b"glyf", true) => glyf_t = Some(d),
            (b"loca", true) => {}
            (b"hmtx", true) => hmtx_t = Some(d),
            _ => {
                tables.insert(e.tag, d);
            }
        }
        let _ = e.orig;
    }
    if let Some(gt) = glyf_t {
        let (glyf, loca, xmins, index_format) = untransform_glyf(&gt);
        tables.insert(*b"glyf", glyf);
        tables.insert(*b"loca", loca);
        let head = tables.get_mut(b"head").unwrap();
        head[50..52].copy_from_slice(&index_format.to_be_bytes());
        if let Some(ht) = hmtx_t {
            let num_glyphs = u16::from_be_bytes([tables[b"maxp"][4], tables[b"maxp"][5]]) as usize;
            let hh = &tables[b"hhea"];
            let num_hm = u16::from_be_bytes([hh[34], hh[35]]) as usize;
            tables.insert(*b"hmtx", untransform_hmtx(&ht, num_glyphs, num_hm, &xmins));
        }
    }
    if let Some(f) = &family {
        let n = rename(&tables[b"name"], f);
        tables.insert(*b"name", n);
    }
    if let Some(lh) = line_height {
        let head = &tables[b"head"];
        let upem = u16::from_be_bytes([head[18], head[19]]) as f64;
        let hh = &tables[b"hhea"];
        let (asc, desc) = (i16::from_be_bytes([hh[4], hh[5]]) as f64, i16::from_be_bytes([hh[6], hh[7]]) as f64);
        let extra = lh * upem - (asc - desc);
        let a = (asc + extra / 2.0).round() as i16;
        let d = (desc - extra / 2.0).round() as i16;
        let hh = tables.get_mut(b"hhea").unwrap();
        hh[4..6].copy_from_slice(&a.to_be_bytes());
        hh[6..8].copy_from_slice(&d.to_be_bytes());
        hh[8..10].copy_from_slice(&0i16.to_be_bytes());
        // OS/2: the typographic metrics (USE_TYPO_METRICS) and Windows' own
        let os2 = tables.get_mut(b"OS/2").unwrap();
        os2[68..70].copy_from_slice(&a.to_be_bytes());
        os2[70..72].copy_from_slice(&d.to_be_bytes());
        os2[72..74].copy_from_slice(&0i16.to_be_bytes());
        os2[74..76].copy_from_slice(&(a as u16).to_be_bytes());
        os2[76..78].copy_from_slice(&(-d as u16).to_be_bytes());
        eprintln!("line height {lh}: ascender {a}, descender {d} of {upem}");
    }
    if !freeze.is_empty() {
        if let Some(gsub) = tables.get(b"GSUB") {
            let fs: Vec<&str> = freeze.iter().map(String::as_str).collect();
            let sub = feature_map(gsub, &fs);
            let mut cmap = read_cmap(&tables[b"cmap"]);
            let mut changed = 0;
            for g in cmap.values_mut() {
                if let Some(n) = sub.get(g) {
                    *g = *n;
                    changed += 1;
                }
            }
            eprintln!("freeze {:?}: {} substitutions, {} code points remapped", fs, sub.len(), changed);
            tables.insert(*b"cmap", write_cmap(&cmap));
        }
    }
    // the sfnt
    let n = tables.len();
    let mut out = Vec::new();
    be32(&mut out, flavor);
    be16(&mut out, n as u16);
    let mut sr = 1;
    let mut es = 0u16;
    while sr * 2 <= n {
        sr *= 2;
        es += 1;
    }
    be16(&mut out, (sr * 16) as u16);
    be16(&mut out, es);
    be16(&mut out, ((n - sr) * 16) as u16);
    if let Some(h) = tables.get_mut(b"head") {
        h[8..12].copy_from_slice(&[0, 0, 0, 0]);
    }
    let mut off = 12 + 16 * n;
    let mut body = Vec::new();
    let mut head_at = 0;
    for (tag, d) in &tables {
        out.extend_from_slice(tag);
        be32(&mut out, checksum(d));
        be32(&mut out, off as u32);
        be32(&mut out, d.len() as u32);
        if tag == b"head" {
            head_at = off;
        }
        body.extend_from_slice(d);
        off += d.len();
        while body.len() % 4 != 0 {
            body.push(0);
            off += 1;
        }
    }
    out.extend_from_slice(&body);
    let adj = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
    out[head_at + 8..head_at + 12].copy_from_slice(&adj.to_be_bytes());
    std::fs::write(output, &out).expect("write");
    eprintln!("{output}: {} tables, {} bytes", n, out.len());
}
