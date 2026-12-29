# Localization

VoltGet's desktop UI (main window, tool windows, tray, window titles) is
translated into 25 languages. The installer is translated into 16 of them:
those that Tauri's NSIS bundler can build without custom translation files.

## Languages

| Code | Language | Script / direction | Installer |
|---|---|---|---|
| `en` | English | Latin | English |
| `ar-EG` | Arabic (Egypt): professional Egyptian Arabic | Arabic, RTL | Arabic |
| `ar` | Arabic: Modern Standard | Arabic, RTL | Arabic |
| `fr` | French | Latin | French |
| `de` | German | Latin | German |
| `es` | Spanish (international) | Latin | Spanish |
| `pt-BR` | Portuguese (Brazil) | Latin | PortugueseBR |
| `it` | Italian | Latin | Italian |
| `tr` | Turkish | Latin | Turkish |
| `ru` | Russian | Cyrillic | Russian |
| `uk` | Ukrainian | Cyrillic | Ukrainian |
| `pl` | Polish | Latin | — (English) |
| `nl` | Dutch | Latin | Dutch |
| `cs` | Czech | Latin | — (English) |
| `ro` | Romanian | Latin | — (English) |
| `el` | Greek | Greek | — (English) |
| `fa` | Persian | Arabic, RTL | — (English) |
| `hi` | Hindi | Devanagari | — (English) |
| `id` | Indonesian | Latin | — (English) |
| `vi` | Vietnamese | Latin | Vietnamese |
| `th` | Thai | Thai | — (English) |
| `ja` | Japanese | CJK | Japanese |
| `ko` | Korean | Hangul | Korean |
| `zh-CN` | Chinese (Simplified) | CJK | SimpChinese |
| `zh-TW` | Chinese (Traditional, Taiwan) | CJK | TradChinese |

"VoltGet" and "Volt Boost" are never translated or transliterated. The
validator checks this.

### Installer gaps

Tauri 2.11 ships its own installer strings for these NSIS languages only:
English, Arabic, Bulgarian, Dutch, French, German, Italian, Japanese, Korean,
Norwegian, Persian, Portuguese, PortugueseBR, Russian, SimpChinese, Spanish,
SpanishInternational, Swedish, TradChinese, Turkish, Ukrainian, Vietnamese.
`tauri.conf.json` enables the ones VoltGet's UI also speaks. **Polish, Czech,
Romanian, Greek, Hindi, Indonesian and Thai** have no Tauri installer
translation. **Persian** has one, keyed "Persian", but NSIS names the language
"Farsi" (`Farsi.nlf`), so `makensis` fails with "Persian" and Tauri has no
"Farsi" strings. These eight get the English installer. The app itself still
starts in their language (see below). Closing this gap needs a custom `.nsh`
per language (`bundle.windows.nsis.customLanguageFiles`) with every Tauri
installer string translated. This phase deliberately does not do that.

The installer hooks (`src-tauri/installer/hooks.nsh`) print no custom text,
so a localized installer shows no stray English lines.

## First launch: which language

The UI language is the stored preference `language` (`system` or a locale
code). Without one, the first launch picks:

1. **The installer's language, when it was a real choice.** The installer
   writes its LCID to `HKCU\Software\VoltGet\InstallerLanguage`.
   - Same language as Windows: Windows' more specific form wins. A generic
     Arabic installer on `ar-EG` Windows gives `ar-EG`.
   - English on a Windows language the installer could not offer (Polish,
     Hindi…): that was the installer's fallback, not a choice. Windows wins.
     `pl-PL` Windows + English installer → Polski.
   - Anything else was picked in the selector, so it wins and is stored.
2. **Windows' preferred UI languages** (`GetUserPreferredUILanguages`), mapped:
   `ar-EG` → `ar-EG`, other `ar-*` → `ar`; `zh-TW`/`zh-HK`/`zh-MO`/`zh-Hant` →
   `zh-TW`, other Chinese (`zh-SG`, `zh-Hans`…) → `zh-CN`; any `pt-*` → `pt-BR`;
   `es-MX` and every other Spanish → `es`; otherwise the base language.
3. **English.**

The language is stored only when the user chose it. An upgrade never resets
it: the installer hint is read only while no preference exists. Options ›
General › Language offers "System default" plus each language in its own name
and script.

## Files

```
apps/desktop/src/renderer/src/i18n/
  locales.ts        supported locales, native names, RTL set, tag matching, first-run rule
  message.ts        the ICU subset: {var}, plural (# and =N), select
  format.ts         bytes, speeds, durations, dates via Intl for the active locale
  index.tsx         provider; lazy-loads locales/<code>.json; t() with typed keys
  locales/<code>.json  one flat file per locale, keys sorted
```

- **Keys are semantic** (`toolbar.pauseAll`, `confirm.delete.title`), never the
  English sentence.
- **English is the schema.** `en.json` defines every key and its variables;
  `MessageKey` is derived from it, so a typo in `t('…')` fails the type check.
- **Lazy loading.** Each locale is a separate chunk (`import.meta.glob`), so only
  English and the active language are loaded.
- **Missing keys:** in development a missing key renders as `[missing:key]`. In
  production it falls back to English. The validator keeps the count at zero.
- **Plurals** use the language's CLDR categories from `Intl.PluralRules`:
  Arabic zero/one/two/few/many/other; Russian, Ukrainian, Polish and Czech
  one/few/many/other; Romanian one/few/other; French, Spanish, Portuguese and
  Italian one/many/other; CJK, Thai, Indonesian and Vietnamese other only.
- **Apostrophes are plain text.** ICU's quoting rules are not used.
- **Numbers, sizes, speeds and dates** are formatted with `Intl` for the active
  locale (Arabic-Indic digits in Arabic and Persian, for example). Strings
  never contain formatted numbers, only `{var}` or `#`.
- **File system paths never depend on the UI language.** Category folder names
  are stored in the Core settings when they are created. Changing the language
  does not move or rename folders.

## Right-to-left

`ar`, `ar-EG` and `fa` set `dir="rtl"` on the document. Layout uses logical
properties (`margin-inline-start`, `inset-inline-end`), so the sidebar, table,
menus, dialogs and the Frame button order mirror automatically. URLs, paths,
file names and hashes are wrapped in `<bdi dir="ltr">` so they read correctly
inside RTL text. Numeric table columns stay end-aligned.

## Fonts

No fonts are bundled for non-Latin scripts. Inter (bundled for Latin, Cyrillic,
Greek and Vietnamese) comes first. Each script then falls back to the Windows
UI font made for it (`styles/tokens.css`, `:lang(...)`):

| Script | Font |
|---|---|
| Arabic, Persian | Segoe UI (line height 1.5) |
| Devanagari (hi) | Nirmala UI (line height 1.55) |
| Thai | Leelawadee UI (line height 1.55) |
| Japanese | Yu Gothic UI, Meiryo UI |
| Korean | Malgun Gothic |
| Simplified Chinese | Microsoft YaHei UI |
| Traditional Chinese | Microsoft JhengHei UI |

## Window titles and tray

Tool window titles follow `window.titleFormat` ("{title} — VoltGet") and change
live with the language. The tray tooltip and every tray menu item are sent to
the shell from the renderer (`set_tray_menu`), so they switch language together
with the UI.

## Validation

```
cd apps/desktop
npm run check:locales      # src/renderer/src/test/locales.test.ts, also part of `npm test`
```

For every locale the validator checks:

- one file per supported locale, no others;
- exactly the English keys: none missing, none extra, no duplicates;
- every message parses, and uses the same variables as English;
- every plural has exactly the CLDR categories of that language;
- it is really translated: at most 4% of messages may equal English
  (loanwords, units);
- "VoltGet" and "Volt Boost" are kept wherever English has them.

## Adding a locale

1. Add the code to `SUPPORTED_LOCALES` and `NATIVE_NAMES` in `i18n/locales.ts`.
   If it is written right-to-left, also add it to `RTL`. Add any tag mapping to
   `matchTag`.
2. Add it to `LANGUAGES` in `src-tauri/src/prefs.rs` (the stored preference is
   validated there).
3. Create `locales/<code>.json` with every key of `en.json`, then run
   `npm run check:locales` until it passes.
4. If the script needs it, add a `:lang(<code>)` font fallback in `tokens.css`.
5. If Tauri's NSIS bundler has that language, add it to
   `bundle.windows.nsis.languages` and to `INSTALLER_LOCALES` in `locales.ts`.
   Otherwise list it under "Installer gaps" above.

## Adding or changing a string

Add the key to `en.json` and use it with `t('key')`. Then add it to every
locale. `npm run check:locales` lists each locale that lacks it. If a string's
meaning changes, change its key rather than editing English alone, so no
translation keeps the old meaning.
