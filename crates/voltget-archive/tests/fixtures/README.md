# Committed archive fixtures

Five small archives, checked in rather than built at test time, because the
tools that make them are not on every machine and because the point of these
particular tests is that VoltGet reads **another tool's** output.

Everything else in the archive tests is generated: `voltget_archive::testing`
writes ZIP and TAR byte by byte, and the `.7z` and password fixtures are built
by running 7-Zip's own `a` command. These five are the cases neither of those
can cover.

| file | made by | holds |
|---|---|---|
| `sample.tar.bz2` | Python `bz2` (libbz2), level 9 | the tar below |
| `sample.tar.xz` | Python `lzma` (liblzma), xz, preset 6 | the tar below |
| `sample.rar` | WinRAR 6.24 `Rar.exe`, RAR5, `-m5` | the three files |
| `multi.part1.rar`, `.part2`, `.part3` | WinRAR 6.24, RAR5, `-m0 -v2k` | the same three, split |

The tar and every RAR hold the same three entries, chosen so one comparison
checks a plain name, a subfolder and a non-Latin one:

| entry | bytes |
|---|---|
| `readme.txt` | `VoltGet archive fixture\n` |
| `data/payload.bin` | 4096 bytes of `(i * 37 + 11) & 0xFF` |
| `مجلد/ملف.txt` | `عربي` in UTF-8 |

The payload is a formula rather than random data so the test can regenerate
what it expects instead of storing it: `fixture_tree()` in `sevenzip.rs` is
the same arithmetic. A mismatch is then a real difference and never a stale
expectation.

## Why not 7-Zip

7-Zip is the thing under test, so using it to build the input would prove
less. It also cannot write a RAR at all — it only reads them — which is the
whole reason WinRAR appears here.

## Rebuilding them

They should not need rebuilding; they are inputs, not outputs, and changing
them changes what the tests mean. If one is ever regenerated, both tools must
be present and the commands are:

```
rar a -r -ep1 -m5 -ma5 sample.rar .
rar a -r -ep1 -m0 -ma5 -v2k multi.rar .
```

with `.tar.bz2` and `.tar.xz` written from the same ustar tar through
`bz2.compress(data, 9)` and `lzma.compress(data, format=FORMAT_XZ, preset=6)`.
The tar is built with `mtime`, `uid` and `gid` zeroed so it is reproducible.

RAR volumes are **not** byte-reproducible — the format records a creation
time — so a regenerated set will differ from the committed one even with
identical inputs. That is fine: the committed bytes are what the tests read,
and they do not change on their own.
