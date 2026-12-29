#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Every language has every sentence, with the same places for values and the plural forms it needs.

    python tools/check_strings.py [language ...]
"""
import pathlib, re, sys
import xml.etree.ElementTree as T

RES = pathlib.Path(__file__).resolve().parent.parent / "app/src/main/res"
# The forms Android asks for (Unicode CLDR).
FORMS = {
    "ar": "zero one two few many other", "cs": "one few many other", "de": "one other", "en": "one other", "es": "one many other", "fa": "one other",
    "fr": "one many other", "hi": "one other", "in": "other", "it": "one many other", "ja": "other", "ko": "other", "pl": "one few many other",
    "pt-rBR": "one many other", "ru": "one few many other", "tr": "one other", "uk": "one few many other", "vi": "other", "zh-rCN": "other",
}
PLACE = re.compile(r"%(?:\d+\$)?[ds%]")
# The same word in many languages, or a name.
SAME = {"Wi-Fi", "VPN", "Proxy", "Torrents", "Ethernet", "VoltGet", "https://, ftp:// or magnet:"}


def read(folder):
    texts, plurals = {}, {}
    for e in T.parse(RES / folder / "strings.xml").getroot():
        if e.get("translatable") == "false":
            continue
        if e.tag == "string":
            texts[e.get("name")] = e.text or ""
        else:
            plurals[e.get("name")] = {i.get("quantity"): i.text or "" for i in e}
    return texts, plurals


def problems(code, english):
    texts, plurals = read(f"values-{code}")
    want, many = english
    for n in sorted((want.keys() ^ texts.keys()) | (many.keys() ^ plurals.keys())):
        yield f"{n}: {'missing' if n in want or n in many else 'not in English'}"
    for n in want.keys() & texts.keys():
        if sorted(PLACE.findall(want[n])) != sorted(PLACE.findall(texts[n])):
            yield f"{n}: other places than {want[n]!r}: {texts[n]!r}"
        if re.search(r"(?<!\\)['\"]", texts[n]):
            yield f"{n}: a quotation mark without a backslash"
        if texts[n] == want[n] and len(want[n]) > 12 and want[n] not in SAME:
            yield f"{n}: still English: {want[n]!r}"
    for n in many.keys() & plurals.keys():
        if set(plurals[n]) != set(FORMS[code].split()):
            yield f"{n}: forms {sorted(plurals[n])}, needs {FORMS[code]}"
        for q, t in plurals[n].items():
            # "One file" may say it in words.
            if "%1$d" not in t and q not in ("zero", "one", "two"):
                yield f"{n}/{q}: no number: {t!r}"


english = read("values")
codes = sys.argv[1:] or sorted(p.name[7:] for p in RES.glob("values-*") if (p / "strings.xml").exists() and p.name != "values-night")
bad = [f"{c}: {p}" for c in codes for p in problems(c, english)]
print("\n".join(bad) or f"{len(codes)} languages, {len(english[0])} sentences and {len(english[1])} plurals each")
sys.exit(bool(bad))
