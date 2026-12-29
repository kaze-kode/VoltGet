// SPDX-License-Identifier: AGPL-3.0-only
//! Sources and mirrors: one logical download, more than one address it can
//! come from. See `docs/SOURCES.md`.
//!
//! Source 0 is the address the download was created with. Mirrors are other
//! addresses the user (or a rule, or a provider) says hold the same file.
//! Saying so is not enough: before a mirror's bytes join a partial file, its
//! identity must be established by evidence VoltGet can check:
//!
//! * **a trusted checksum** the finished file will be verified against (then
//!   a wrong guess costs a failed verification, never a wrong file);
//! * **the same strong validator** (an `ETag` without `W/`) from both;
//! * **the same size and the same bytes where it was compared**: samples of
//!   what is already on disk, fetched from the mirror and compared byte for
//!   byte (a content fingerprint, `vault::fingerprint`); one sample that
//!   differs proves a different file;
//! * **the same size and the same `Last-Modified`**, confirmed by the user.
//!
//! Size alone never is. A mirror that cannot be shown to be the same file
//! can only be used from the start, and only when the user says so.
//!
//! Several sources feed one file at once only with a trusted SHA-2 checksum
//! (MP3 Phase F; `sha2_trusted` in `lib.rs`, the engine's mirror lanes in
//! `voltget_core::session`); otherwise failover moves the whole download to
//! one other source. See `docs/SOURCES.md`.
//!
//! A mirror's own login (written into its address, or saved for its site)
//! is never kept here: the address is stored without it, and the login is
//! sealed with the download's other secrets.

use serde::{Deserialize, Serialize};

use crate::ErrorCode;

pub const MAX_SOURCES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddedBy {
    User,
    Rule,
    Provider,
    Browser,
}

/// What a source was last seen to be.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    pub size: Option<u64>,
    /// A strong `ETag`, quotes included. Weak ones are not kept: they prove
    /// nothing about bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strong_etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    pub at_unix: u64,
}

/// Whether a source holds the same file as the download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Compatibility {
    /// Not looked at yet.
    Unknown,
    /// Same file, and on what evidence.
    SameByChecksum,
    SameByValidator,
    /// The same size, and samples of what is already on disk were fetched
    /// from it and matched byte for byte.
    SameByFingerprint,
    SameBySizeAndDateConfirmed,
    /// Could be the same file; nothing proves it. Usable only from the start.
    Unproven,
    /// Not the same file: the size differs. (Different validators alone
    /// prove nothing: two servers of one file may tag it differently, so
    /// that is `Unproven`.)
    Different,
}

impl Compatibility {
    /// Its bytes may join what another source already wrote.
    pub fn can_resume(self) -> bool {
        matches!(
            self,
            Compatibility::SameByChecksum | Compatibility::SameByValidator | Compatibility::SameByFingerprint | Compatibility::SameBySizeAndDateConfirmed
        )
    }

    /// How much the evidence is worth, in the terms of the maturity plan.
    pub fn confidence(self) -> Confidence {
        match self {
            Compatibility::SameByChecksum => Confidence::VerifiedIdentical,
            Compatibility::SameByValidator | Compatibility::SameByFingerprint | Compatibility::SameBySizeAndDateConfirmed => {
                Confidence::StronglyCompatible
            }
            Compatibility::Unproven => Confidence::PossiblyCompatible,
            Compatibility::Different => Confidence::Incompatible,
            Compatibility::Unknown => Confidence::Unknown,
        }
    }
}

/// How far a source's identity is established. Only `VerifiedIdentical`
/// and `StronglyCompatible` may continue what another source wrote.
///
/// `VerifiedIdentical` is the only one that also holds against a mirror
/// that lies: the result is checked against a checksum the user gave. A
/// strong `ETag`, a content fingerprint and a confirmed date are strong
/// evidence against a *different version* (the mistake mirrors make), and
/// the engine still refuses a response that contradicts what it started
/// from; a mirror that deliberately serves other bytes is caught only by a
/// checksum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    VerifiedIdentical,
    StronglyCompatible,
    PossiblyCompatible,
    Incompatible,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub id: u32,
    pub url: String,
    pub added_by: AddedBy,
    pub added_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<Seen>,
    pub compatibility: Compatibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure_code: Option<ErrorCode>,
    #[serde(default)]
    pub bytes_delivered: u64,
    /// The user confirmed this source is the same file on size and date.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confirmed: bool,
}

/// One switch from a source to another, and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Switch {
    pub at_unix: u64,
    pub from: u32,
    pub to: u32,
    /// The failure that moved it, or `None` when the user chose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub because: Option<ErrorCode>,
    pub compatibility: Compatibility,
    /// Kept what was already downloaded (true) or started over.
    pub resumed: bool,
}

/// The sources of one download.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Sources {
    pub list: Vec<Source>,
    /// The source in use.
    pub active: u32,
    #[serde(default)]
    pub switches: Vec<Switch>,
    /// What was already on disk when the source in use took over: what it
    /// has delivered since is the download's progress less this.
    #[serde(default)]
    pub active_since_bytes: u64,
}

/// The identity of the download itself: what its first source was seen to
/// be, and whether a trusted checksum will check the result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reference {
    pub seen: Option<Seen>,
    pub trusted_checksum: bool,
}

/// How a mirror compares with the download.
pub fn judge(reference: &Reference, mirror: &Seen, confirmed: bool) -> Compatibility {
    let r = reference.seen.clone().unwrap_or_default();
    // A size both know and that differs settles it.
    if let (Some(a), Some(b)) = (r.size, mirror.size) {
        if a != b {
            return Compatibility::Different;
        }
    }
    if let (Some(a), Some(b)) = (&r.strong_etag, &mirror.strong_etag) {
        if a == b {
            return Compatibility::SameByValidator;
        }
    }
    if reference.trusted_checksum && r.size.is_some() && r.size == mirror.size {
        return Compatibility::SameByChecksum;
    }
    let same_date = matches!((&r.last_modified, &mirror.last_modified), (Some(a), Some(b)) if a == b);
    if r.size.is_some() && r.size == mirror.size && same_date && confirmed {
        return Compatibility::SameBySizeAndDateConfirmed;
    }
    Compatibility::Unproven
}

/// What Refresh Download Address found a new link to be (ENG-045): the
/// verdict a mirror gets, its size when it answered, and why it could not be
/// checked when it did not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshCheck {
    pub compatibility: Compatibility,
    pub size: Option<u64>,
    pub reason: Option<String>,
}

/// The registrable part of an address's host (near enough: see
/// `voltget_core::source::page::site_of`), for matching a link the browser
/// sends to a download whose link is being refreshed (ENG-045).
pub fn site_of_url(url: &str) -> Option<String> {
    url::Url::parse(url).ok()?.host_str().map(voltget_core::source::page::site_of)
}

/// Whether a failure is one another source could get around.
pub fn worth_failing_over(code: ErrorCode) -> bool {
    use ErrorCode as C;
    matches!(
        code,
        C::HttpNotFound | C::HttpGone | C::HttpForbidden | C::HttpRejected | C::HttpServerError | C::HttpThrottled | C::DnsFailed | C::ConnectionFailed | C::Timeout | C::Stalled | C::TlsFailed | C::HttpUnauthorized
    )
}

/// What failover would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub to: u32,
    /// Keep what is on disk.
    pub resume: bool,
}

impl Sources {
    pub fn new(url: &str, now: u64) -> Self {
        Sources {
            list: vec![Source {
                id: 0,
                url: url.to_string(),
                added_by: AddedBy::User,
                added_unix: now,
                seen: None,
                compatibility: Compatibility::SameByValidator,
                last_success_unix: None,
                last_failure_unix: None,
                last_failure_code: None,
                bytes_delivered: 0,
                confirmed: false,
            }],
            active: 0,
            switches: Vec::new(),
            active_since_bytes: 0,
        }
    }

    pub fn active_source(&self) -> Option<&Source> {
        self.list.iter().find(|s| s.id == self.active)
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut Source> {
        self.list.iter_mut().find(|s| s.id == id)
    }

    /// Add a mirror. The address must be http(s) or ftp(s), and not one the
    /// download already has.
    pub fn add(&mut self, url: &str, by: AddedBy, now: u64) -> Result<u32, String> {
        let url = url.trim();
        let parsed = url::Url::parse(url).map_err(|_| "that is not an address".to_string())?;
        if !matches!(parsed.scheme(), "http" | "https" | "ftp" | "ftps" | "ftpes") || parsed.host_str().is_none_or(str::is_empty) {
            return Err("a mirror must be an http, https or ftp address".into());
        }
        let key = crate::batch::dedupe_key(url);
        if self.list.iter().any(|s| crate::batch::dedupe_key(&s.url) == key) {
            return Err("the download already has that address".into());
        }
        if self.list.len() >= MAX_SOURCES {
            return Err(format!("at most {MAX_SOURCES} addresses for one download"));
        }
        let id = self.list.iter().map(|s| s.id).max().unwrap_or(0) + 1;
        self.list.push(Source {
            id,
            url: url.to_string(),
            added_by: by,
            added_unix: now,
            seen: None,
            compatibility: Compatibility::Unknown,
            last_success_unix: None,
            last_failure_unix: None,
            last_failure_code: None,
            bytes_delivered: 0,
            confirmed: false,
        });
        Ok(id)
    }

    /// Take a mirror away. The first address and the one in use stay.
    pub fn remove(&mut self, id: u32) -> Result<(), String> {
        if id == 0 || id == self.active {
            return Err("the download's own address and the one in use cannot be removed".into());
        }
        let before = self.list.len();
        self.list.retain(|s| s.id != id);
        if self.list.len() == before {
            return Err("there is no such address".into());
        }
        Ok(())
    }

    /// The next source to try after `failed` failed with `code`: the first
    /// other source, in the order they were added, that is not known to be a
    /// different file and did not itself fail with the same code since it
    /// was last seen working. Resumes only where identity is established;
    /// an unproven one is offered only as a fresh start and never chosen
    /// automatically (`automatic`).
    pub fn plan(&self, code: ErrorCode, automatic: bool) -> Option<Plan> {
        if !worth_failing_over(code) {
            return None;
        }
        self.list
            .iter()
            .filter(|s| s.id != self.active)
            .filter(|s| s.compatibility != Compatibility::Different)
            .filter(|s| !(s.last_failure_code == Some(code) && s.last_failure_unix > s.last_success_unix))
            .find_map(|s| {
                if s.compatibility.can_resume() {
                    Some(Plan { to: s.id, resume: true })
                } else if !automatic && matches!(s.compatibility, Compatibility::Unproven | Compatibility::Unknown) {
                    Some(Plan { to: s.id, resume: false })
                } else {
                    None
                }
            })
    }

    /// Record a switch.
    /// The download finished from its active source: that source works, so a
    /// failure it had before no longer keeps it from being chosen again.
    ///
    /// `bytes` is the finished size: the source in use is credited with what
    /// it delivered since it took over, not what earlier sources wrote.
    pub fn record_success(&mut self, bytes: u64, now: u64) {
        let active = self.active;
        let since = self.active_since_bytes;
        if let Some(s) = self.get_mut(active) {
            s.last_success_unix = Some(now);
            s.bytes_delivered = s.bytes_delivered.saturating_add(bytes.saturating_sub(since));
        }
        self.active_since_bytes = bytes;
    }

    /// Mirrors fed the file at once (`credits`: source, bytes it wrote that
    /// were the file's). Each is credited with its bytes and has worked; the
    /// source in use is credited, by [`Self::record_success`], only with the
    /// rest. No byte is credited twice.
    ///
    /// Each is now known to be the same file by checksum: the engine compared
    /// its bytes with the file's before it wrote any, and the finished file
    /// passed the SHA-2 check that let it feed the file at all.
    pub fn credit_mirrors(&mut self, credits: &[(u32, u64)], now: u64) {
        for (id, bytes) in credits {
            if *id == self.active {
                continue;
            }
            let credited = match self.get_mut(*id) {
                Some(s) => {
                    s.bytes_delivered = s.bytes_delivered.saturating_add(*bytes);
                    s.last_success_unix = Some(now);
                    s.compatibility = Compatibility::SameByChecksum;
                    true
                }
                None => false,
            };
            if credited {
                self.active_since_bytes = self.active_since_bytes.saturating_add(*bytes);
            }
        }
    }

    /// Switch to `to`. `at_bytes` is what is on disk now: credited to the
    /// source that is left (what it delivered since it took over) and, when
    /// the new one `resumed` from it, where the new one starts.
    pub fn switch_to(&mut self, to: u32, because: Option<ErrorCode>, resumed: bool, at_bytes: u64, now: u64) {
        let from = self.active;
        let since = self.active_since_bytes;
        if let Some(s) = self.get_mut(from) {
            s.bytes_delivered = s.bytes_delivered.saturating_add(at_bytes.saturating_sub(since));
            if let Some(code) = because {
                s.last_failure_unix = Some(now);
                s.last_failure_code = Some(code);
            }
        }
        self.active_since_bytes = if resumed { at_bytes } else { 0 };
        let compatibility = self.get_mut(to).map(|s| s.compatibility).unwrap_or(Compatibility::Unknown);
        self.active = to;
        self.switches.push(Switch { at_unix: now, from, to, because, compatibility, resumed });
        if self.switches.len() > 32 {
            self.switches.remove(0);
        }
    }

    /// Read from disk: a list without its first source gets it back from
    /// `url`, ids made unique, `active` pointed at a real source.
    pub fn repaired(mut self, url: &str, now: u64) -> Self {
        if !self.list.iter().any(|s| s.id == 0) {
            let first = Sources::new(url, now).list.remove(0);
            self.list.insert(0, first);
        }
        let mut seen = std::collections::BTreeSet::new();
        self.list.retain(|s| seen.insert(s.id));
        self.list.truncate(MAX_SOURCES);
        if !self.list.iter().any(|s| s.id == self.active) {
            self.active = 0;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirrors_feeding_the_file_at_once_are_each_credited_once() {
        let mut s = Sources::new("https://a.example/f.iso", 1);
        let b = s.add("https://b.example/f.iso", AddedBy::User, 1).unwrap();
        let c = s.add("https://c.example/f.iso", AddedBy::User, 1).unwrap();
        // A 1000-byte file: the mirrors wrote 300 and 100 of it, the source
        // in use the rest. An unknown source and the active one are ignored.
        s.credit_mirrors(&[(b, 300), (c, 100), (99, 50), (0, 7)], 2);
        s.record_success(1000, 2);
        let got: Vec<u64> = s.list.iter().map(|x| x.bytes_delivered).collect();
        assert_eq!(got, vec![600, 300, 100]);
        assert_eq!(got.iter().sum::<u64>(), 1000, "every byte once");
        assert_eq!(s.get_mut(b).unwrap().last_success_unix, Some(2));
        assert_eq!(s.get_mut(c).unwrap().compatibility, Compatibility::SameByChecksum);
    }

    #[test]
    fn each_source_is_credited_with_what_it_delivered() {
        let mut s = Sources::new("https://a.example/f.iso", 1);
        let m = s.add("https://b.example/f.iso", AddedBy::User, 1).unwrap();
        s.get_mut(m).unwrap().compatibility = Compatibility::SameByFingerprint;
        // The first source wrote 600 bytes, then failed; the mirror resumed.
        s.switch_to(m, Some(ErrorCode::HttpNotFound), true, 600, 2);
        s.record_success(1000, 3);
        assert_eq!(s.list[0].bytes_delivered, 600);
        assert_eq!(s.get_mut(m).unwrap().bytes_delivered, 400);
        // A switch that starts over credits the new source from zero.
        let n = s.add("https://c.example/f.iso", AddedBy::User, 4).unwrap();
        s.switch_to(n, None, false, 1000, 5);
        s.record_success(1000, 6);
        assert_eq!(s.get_mut(n).unwrap().bytes_delivered, 1000);
    }

    #[test]
    fn a_fingerprint_resumes_and_is_strong_but_not_verified() {
        assert!(Compatibility::SameByFingerprint.can_resume());
        assert_eq!(Compatibility::SameByFingerprint.confidence(), Confidence::StronglyCompatible);
        assert_eq!(Compatibility::SameByChecksum.confidence(), Confidence::VerifiedIdentical);
        assert_eq!(Compatibility::Unproven.confidence(), Confidence::PossiblyCompatible);
        assert!(!Compatibility::Unproven.can_resume());
    }

    #[test]
    fn a_source_that_worked_again_is_chosen_again() {
        let mut s = Sources::new("https://a.example/f.iso", 1);
        let m = s.add("https://b.example/f.iso", AddedBy::User, 1).unwrap();
        s.get_mut(m).unwrap().compatibility = Compatibility::SameByValidator;
        s.switch_to(m, Some(ErrorCode::HttpServerError), true, 0, 2);
        s.get_mut(0).unwrap().compatibility = Compatibility::SameByValidator;
        s.get_mut(m).unwrap().last_failure_code = Some(ErrorCode::HttpServerError);
        s.get_mut(m).unwrap().last_failure_unix = Some(3);
        s.switch_to(0, Some(ErrorCode::HttpServerError), true, 0, 4);
        assert!(s.plan(ErrorCode::HttpServerError, true).is_none(), "it failed with this code last time");
        // It worked since: it may be chosen again.
        s.switch_to(m, None, true, 0, 5);
        s.record_success(1000, 6);
        assert_eq!(s.get_mut(m).unwrap().bytes_delivered, 1000);
        s.switch_to(0, None, true, 0, 7);
        assert_eq!(s.plan(ErrorCode::HttpServerError, true).map(|p| p.to), Some(m));
    }

    fn seen(size: u64, etag: Option<&str>, date: Option<&str>) -> Seen {
        Seen { size: Some(size), strong_etag: etag.map(String::from), last_modified: date.map(String::from), at_unix: 0 }
    }

    #[test]
    fn size_alone_never_proves_a_mirror() {
        let r = Reference { seen: Some(seen(100, None, None)), trusted_checksum: false };
        assert_eq!(judge(&r, &seen(100, None, None), false), Compatibility::Unproven);
        assert_eq!(judge(&r, &seen(100, None, None), true), Compatibility::Unproven, "confirmation needs a date too");
        assert_eq!(judge(&r, &seen(101, None, None), false), Compatibility::Different);
    }

    #[test]
    fn a_strong_validator_a_checksum_or_a_confirmed_date_do() {
        let r = Reference { seen: Some(seen(100, Some("\"abc\""), Some("Mon"))), trusted_checksum: false };
        assert_eq!(judge(&r, &seen(100, Some("\"abc\""), None), false), Compatibility::SameByValidator);
        assert_eq!(judge(&r, &seen(100, Some("\"xyz\""), Some("Mon")), false), Compatibility::Unproven);
        assert_eq!(judge(&r, &seen(100, Some("\"xyz\""), Some("Mon")), true), Compatibility::SameBySizeAndDateConfirmed);
        let r = Reference { seen: Some(seen(100, None, None)), trusted_checksum: true };
        assert_eq!(judge(&r, &seen(100, None, None), false), Compatibility::SameByChecksum);
        assert_eq!(judge(&r, &seen(99, None, None), false), Compatibility::Different, "a checksum does not excuse another size");
    }

    #[test]
    fn failover_resumes_only_on_proof_and_never_picks_an_unproven_one_by_itself() {
        let mut s = Sources::new("https://a.example/f.iso", 0);
        let unproven = s.add("https://b.example/f.iso", AddedBy::User, 0).unwrap();
        let proven = s.add("https://c.example/f.iso", AddedBy::User, 0).unwrap();
        s.get_mut(unproven).unwrap().compatibility = Compatibility::Unproven;
        s.get_mut(proven).unwrap().compatibility = Compatibility::SameByValidator;
        assert_eq!(s.plan(ErrorCode::HttpNotFound, true), Some(Plan { to: proven, resume: true }));
        s.get_mut(proven).unwrap().compatibility = Compatibility::Different;
        assert_eq!(s.plan(ErrorCode::HttpNotFound, true), None);
        assert_eq!(s.plan(ErrorCode::HttpNotFound, false), Some(Plan { to: unproven, resume: false }));
        // A failure no mirror could get around.
        assert_eq!(s.plan(ErrorCode::StorageFailed, false), None);
    }

    #[test]
    fn a_source_that_just_failed_the_same_way_is_not_tried_again() {
        let mut s = Sources::new("https://a.example/f", 0);
        let m = s.add("https://m.example/f", AddedBy::User, 0).unwrap();
        s.get_mut(m).unwrap().compatibility = Compatibility::SameByValidator;
        s.switch_to(m, Some(ErrorCode::HttpNotFound), true, 0, 10);
        // Now on the mirror; it fails too, the same way: back to the first?
        // The first failed with 404 and has not worked since.
        assert_eq!(s.plan(ErrorCode::HttpNotFound, true), None);
        assert_eq!(s.switches.len(), 1);
        assert_eq!(s.switches[0].from, 0);
    }

    #[test]
    fn mirrors_are_checked_as_they_are_added() {
        let mut s = Sources::new("https://a.example/f", 0);
        assert!(s.add("javascript:alert(1)", AddedBy::User, 0).is_err());
        assert!(s.add("https://A.example/f#frag", AddedBy::User, 0).is_err(), "the same address");
        assert!(s.add("file:///C:/Windows/x", AddedBy::User, 0).is_err());
        for i in 0..(MAX_SOURCES - 1) {
            s.add(&format!("https://m{i}.example/f"), AddedBy::User, 0).unwrap();
        }
        assert!(s.add("https://one-too-many.example/f", AddedBy::User, 0).is_err());
        assert!(s.remove(0).is_err());
    }

    #[test]
    fn a_damaged_list_is_repaired() {
        let mut s = Sources::new("https://a.example/f", 0);
        s.add("https://b.example/f", AddedBy::User, 0).unwrap();
        s.list.remove(0);
        s.active = 42;
        let s = s.repaired("https://a.example/f", 5);
        assert_eq!(s.list[0].id, 0);
        assert_eq!(s.active, 0);
        assert_eq!(s.list.len(), 2);
    }
}
