// SPDX-License-Identifier: AGPL-3.0-only
//! Which extension launched the host, and whether it is allowed to talk to us.
//!
//! The browser tells the host who it is on the command line, and that is the
//! only authority for the caller's identity — anything the extension says
//! about itself inside a message is informational. The browser has already
//! refused to launch the host for extensions not listed in the host manifest;
//! checking again here is defence in depth against a mis-registered manifest.
//!
//! * Chromium family (Chrome, Edge, Brave, …): `argv[1]` is
//!   `chrome-extension://<32 chars a-p>/`. On Windows `--parent-window=<hwnd>`
//!   follows it.
//! * Firefox: `argv[1]` is the path of the host manifest and `argv[2]` is the
//!   add-on id.

use serde::{Deserialize, Serialize};

/// The caller, as asserted by the browser that launched the host.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "family", content = "extension_id", rename_all = "snake_case")]
pub enum CallerOrigin {
    /// Chrome, Edge, Brave and other Chromium browsers share one origin format;
    /// which browser it is cannot be told from the origin alone.
    Chromium(String),
    Firefox(String),
}

impl CallerOrigin {
    /// Parse the host's command line (without `argv[0]`).
    pub fn from_host_args<I, S>(args: I) -> Option<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let args: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
        let first = args.first()?;
        if let Some(rest) = first.strip_prefix("chrome-extension://") {
            let id = rest.strip_suffix('/').unwrap_or(rest);
            return is_chromium_extension_id(id).then(|| CallerOrigin::Chromium(id.to_string()));
        }
        // Firefox: manifest path first, add-on id second.
        let id = args.get(1)?;
        is_firefox_extension_id(id).then(|| CallerOrigin::Firefox(id.clone()))
    }

    pub fn extension_id(&self) -> &str {
        match self {
            CallerOrigin::Chromium(id) | CallerOrigin::Firefox(id) => id,
        }
    }
}

impl std::fmt::Display for CallerOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallerOrigin::Chromium(id) => write!(f, "chrome-extension://{id}/"),
            CallerOrigin::Firefox(id) => write!(f, "moz-extension:{id}"),
        }
    }
}

/// Chromium extension ids are 32 characters from `a`–`p` (a hex SHA-256 prefix
/// with the digits shifted into letters).
pub fn is_chromium_extension_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// Firefox add-on ids are either an email-like string or a braced GUID. Both
/// are checked strictly enough that nothing path-like or shell-like passes.
pub fn is_firefox_extension_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 80 {
        return false;
    }
    if let Some(guid) = id.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        return guid.len() == 36
            && guid.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_hexdigit(),
            });
    }
    let Some((local, domain)) = id.split_once('@') else {
        return false;
    };
    let ok = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    };
    ok(local) && ok(domain) && !domain.contains('@')
}

/// Extensions permitted to talk to VoltGet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowlist {
    pub chromium: Vec<String>,
    pub firefox: Vec<String>,
}

impl Allowlist {
    /// The ids VoltGet ships with.
    ///
    /// * Chromium: the id derived from the public `key` in the extension's
    ///   manifest, stable for unpacked and self-distributed installs, and
    ///   the id each store assigned (`extensions/store-ids.json`, read at
    ///   build time: the Chrome Web Store's, which Brave and Vivaldi use,
    ///   Edge Add-ons' and Opera Add-ons'). A store id still `null` adds
    ///   nothing; one that is not a well-formed id is ignored.
    /// * Firefox: `voltget@voltget.app`, and AMO's id if it differs.
    pub fn builtin() -> Self {
        let mut a = Self {
            chromium: vec![CHROMIUM_EXTENSION_ID.to_string()],
            firefox: vec![FIREFOX_EXTENSION_ID.to_string()],
        };
        for (package, id) in store_ids(STORE_IDS) {
            let list = match package.as_str() {
                "chromium" if is_chromium_extension_id(&id) => &mut a.chromium,
                "firefox" if is_firefox_extension_id(&id) => &mut a.firefox,
                _ => continue,
            };
            if !list.contains(&id) {
                list.push(id);
            }
        }
        a
    }

    pub fn permits(&self, origin: &CallerOrigin) -> bool {
        match origin {
            CallerOrigin::Chromium(id) => self.chromium.iter().any(|a| a == id),
            CallerOrigin::Firefox(id) => self.firefox.iter().any(|a| a == id),
        }
    }
}

/// The ids the stores assigned, for the release this was built from.
const STORE_IDS: &str = include_str!("../../../extensions/store-ids.json");

/// `(package, id)` for every store whose id is set in a store-ids document.
fn store_ids(doc: &str) -> Vec<(String, String)> {
    let Ok(serde_json::Value::Object(stores)) = serde_json::from_str::<serde_json::Value>(doc) else { return Vec::new() };
    stores
        .values()
        .filter_map(|s| Some((s.get("package")?.as_str()?.to_string(), s.get("id")?.as_str()?.to_string())))
        .collect()
}

/// The Chromium extension id fixed by the manifest's public key.
pub const CHROMIUM_EXTENSION_ID: &str = "bfgekemdofecmkneooondlpeaonfockl";

/// The Firefox add-on id, unchanged since 2.0.0.
pub const FIREFOX_EXTENSION_ID: &str = "voltget@voltget.app";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chromium_and_firefox_launch_arguments() {
        let id = "abcdefghijklmnopabcdefghijklmnop";
        assert_eq!(
            CallerOrigin::from_host_args([format!("chrome-extension://{id}/"), "--parent-window=0".into()]),
            Some(CallerOrigin::Chromium(id.into()))
        );
        assert_eq!(
            CallerOrigin::from_host_args([r"C:\x\com.voltget.native.json", "voltget@voltget.app"]),
            Some(CallerOrigin::Firefox("voltget@voltget.app".into()))
        );
    }

    #[test]
    fn refuses_malformed_or_hostile_origins() {
        for bad in [
            vec!["chrome-extension://short/"],
            vec!["chrome-extension://ABCDEFGHIJKLMNOPABCDEFGHIJKLMNOP/"],
            vec!["chrome-extension://abcdefghijklmnopabcdefghijklmnoz/"],
            vec!["https://evil.example/"],
            vec![],
            vec!["manifest.json"],
            vec!["manifest.json", "evil"],
            vec!["manifest.json", "a@b@c"],
            vec!["manifest.json", "x@../../etc"],
            vec!["manifest.json", "{not-a-guid}"],
        ] {
            assert_eq!(CallerOrigin::from_host_args(bad.clone()), None, "{bad:?}");
        }
        assert!(is_firefox_extension_id("{12345678-1234-1234-1234-123456789abc}"));
    }

    #[test]
    fn store_ids_join_the_allowlist_only_when_set_and_well_formed() {
        let doc = r#"{
            "_about": "x",
            "chrome_web_store": { "id": "abcdefghijklmnopabcdefghijklmnop", "package": "chromium" },
            "edge_add_ons": { "id": null, "package": "chromium" },
            "opera_add_ons": { "id": "not-an-id", "package": "chromium" },
            "firefox_amo": { "id": "voltget@voltget.app", "package": "firefox" }
        }"#;
        let ids = store_ids(doc);
        assert!(ids.contains(&("chromium".into(), "abcdefghijklmnopabcdefghijklmnop".into())));
        assert!(!ids.iter().any(|(_, id)| id == "null"));
        assert!(store_ids("not json").is_empty());
        // The shipped file: every id it sets is well formed, and the built-in
        // list is at least the key-derived id and the Firefox id.
        for (package, id) in store_ids(STORE_IDS) {
            let ok = match package.as_str() {
                "chromium" => is_chromium_extension_id(&id),
                "firefox" => is_firefox_extension_id(&id),
                _ => false,
            };
            assert!(ok, "extensions/store-ids.json has a malformed {package} id: {id}");
        }
        let a = Allowlist::builtin();
        assert!(a.chromium.contains(&CHROMIUM_EXTENSION_ID.to_string()) && a.firefox.contains(&FIREFOX_EXTENSION_ID.to_string()));
    }

    #[test]
    fn allowlist_matches_family_and_id_exactly() {
        let a = Allowlist::builtin();
        assert!(a.permits(&CallerOrigin::Chromium(CHROMIUM_EXTENSION_ID.into())));
        assert!(a.permits(&CallerOrigin::Firefox(FIREFOX_EXTENSION_ID.into())));
        // Same id under the other family is not the same extension.
        assert!(!a.permits(&CallerOrigin::Firefox(CHROMIUM_EXTENSION_ID.into())));
        assert!(!a.permits(&CallerOrigin::Chromium("abcdefghijklmnopabcdefghijklmnop".into())));
        assert!(is_chromium_extension_id(CHROMIUM_EXTENSION_ID));
    }
}
