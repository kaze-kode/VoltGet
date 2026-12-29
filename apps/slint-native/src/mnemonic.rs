// SPDX-License-Identifier: AGPL-3.0-only
//! Access keys for the menu bar and type-ahead in menus (`ui/mnemonics.ts`).
//!
//! Each menu takes the first letter of its own name that no menu before it
//! has taken, so the keys follow the language (Datei is Alt+D). A name with
//! no free Latin letter takes the menu's English letter, shown after the
//! name as Windows shows it: ファイル (F).

use crate::MenuTitleText;

/// The English letter each top-level menu falls back to (File … Help).
const FALLBACK: [char; 6] = ['F', 'E', 'D', 'V', 'T', 'H'];

/// A character's letter with the diacritics taken off, upper case: É is E.
pub fn plain(c: char) -> String {
    let mut buf = [0u8; 4];
    let nfd = icu_normalizer::DecomposingNormalizerBorrowed::new_nfd().normalize(c.encode_utf8(&mut buf)).into_owned();
    nfd.chars().filter(|c| !('\u{300}'..='\u{36f}').contains(c)).collect::<String>().to_uppercase()
}

/// The first letter of a label, for finding an item by typing it.
pub fn initial(label: &str) -> String {
    label.trim().chars().next().map(plain).unwrap_or_default()
}

/// The six titles with their access keys: (key, position in the name or -1).
pub fn mnemonics(labels: &[String]) -> Vec<(char, i32)> {
    let mut used: Vec<char> = Vec::new();
    labels
        .iter()
        .enumerate()
        .map(|(n, label)| {
            for (i, ch) in label.chars().enumerate() {
                let p = plain(ch);
                let mut it = p.chars();
                if let (Some(c), None) = (it.next(), it.next()) {
                    if c.is_ascii_uppercase() && !used.contains(&c) {
                        used.push(c);
                        return (c, i as i32);
                    }
                }
            }
            let wanted = FALLBACK.get(n).copied().unwrap_or('A');
            let key = std::iter::once(wanted).chain('A'..='Z').find(|l| !used.contains(l)).unwrap_or(wanted);
            used.push(key);
            (key, -1)
        })
        .collect()
}

/// What the bar draws for each title (`Labelled`). `pre` is what is drawn to
/// the left of the underlined key: in a right-to-left language the bracketed
/// key follows the name leftwards, ملف(F) reading as "(F)ملف", so only the
/// opening bracket is left of the key.
pub fn titles(labels: &[String], rtl: bool) -> Vec<MenuTitleText> {
    mnemonics(labels)
        .into_iter()
        .zip(labels)
        .map(|((key, at), label)| {
            if at < 0 {
                // " (F)" after the name; in a right-to-left bar Chromium lays its space out at no width (measured:
                // "ملف" then "(F)" with nothing between, the item 65 px), so the drawn text has none there
                let text = if rtl { format!("{label}({key})") } else { format!("{label} ({key})") };
                let pre = if rtl { "(".to_string() } else { format!("{label} (") };
                MenuTitleText { label: label.into(), pre: pre.into(), key: key.to_string().into(), text: text.into() }
            } else {
                let chars: Vec<char> = label.chars().collect();
                MenuTitleText {
                    label: label.into(),
                    text: label.into(),
                    pre: chars[..at as usize].iter().collect::<String>().into(),
                    key: chars[at as usize].to_string().into(),
                }
            }
        })
        .collect()
}

/// Whether Alt plus what the key typed (or the physical letter key held down,
/// for a keyboard in another script) is this access key.
pub fn matches(typed: &str, key: char) -> bool {
    let mut it = typed.chars();
    if let (Some(c), None) = (it.next(), it.next()) {
        if plain(c) == key.to_string() {
            return true;
        }
    }
    held_letter() == Some(key)
}

/// The letter key A–Z held down right now (its position on a US layout, as
/// `KeyboardEvent.code` names it), if any.
#[cfg(not(windows))]
fn held_letter() -> Option<char> {
    // Linux has no question to put about a key outside the key events the
    // window is sent; those are what the caller has already looked at.
    None
}

/// The letter key A–Z held down right now (its position on a US layout, as
/// `KeyboardEvent.code` names it), if any.
#[cfg(windows)]
fn held_letter() -> Option<char> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, MapVirtualKeyW, MAPVK_VSC_TO_VK};
    // the scan codes of the US layout's letters, in A–Z order
    const US: [u32; 26] = [0x1e, 0x30, 0x2e, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18, 0x19, 0x10, 0x13, 0x1f, 0x14, 0x16, 0x2f, 0x11, 0x2d, 0x15, 0x2c];
    US.iter().enumerate().find_map(|(i, sc)| {
        let vk = unsafe { MapVirtualKeyW(*sc, MAPVK_VSC_TO_VK) };
        (vk != 0 && unsafe { GetKeyState(vk as i32) } < 0).then(|| (b'A' + i as u8) as char)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_follow_the_language() {
        let en: Vec<String> = ["File", "Edit", "Downloads", "View", "Tools", "Help"].iter().map(|s| s.to_string()).collect();
        assert_eq!(mnemonics(&en), vec![('F', 0), ('E', 0), ('D', 0), ('V', 0), ('T', 0), ('H', 0)]);
        let de: Vec<String> = ["Datei", "Bearbeiten", "Downloads", "Ansicht", "Extras", "Hilfe"].iter().map(|s| s.to_string()).collect();
        assert_eq!(mnemonics(&de), vec![('D', 0), ('B', 0), ('O', 1), ('A', 0), ('E', 0), ('H', 0)]);
        let ja: Vec<String> = ["ファイル", "編集"].iter().map(|s| s.to_string()).collect();
        assert_eq!(mnemonics(&ja), vec![('F', -1), ('E', -1)]);
        assert_eq!(plain('É'), "E");
        assert_eq!(initial(" über"), "U");
    }

    #[test]
    fn bracketed_key_sides() {
        let ar: Vec<String> = ["ملف", "تحرير"].iter().map(|s| s.to_string()).collect();
        let t = titles(&ar, true);
        assert_eq!((t[0].text.as_str(), t[0].pre.as_str(), t[0].key.as_str()), ("ملف(F)", "(", "F"));
        assert_eq!(t[1].key.as_str(), "E");
        let ja = vec!["ファイル".to_string()];
        assert_eq!(titles(&ja, false)[0].pre.as_str(), "ファイル (");
        let en = vec!["File".to_string()];
        assert_eq!((titles(&en, false)[0].pre.as_str(), titles(&en, false)[0].key.as_str()), ("", "F"));
    }
}
