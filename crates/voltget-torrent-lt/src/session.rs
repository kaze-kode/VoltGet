// SPDX-License-Identifier: AGPL-3.0-only
//! The session: a safe face on `shim/lt_shim.cpp`.
//!
//! Calls marked **blocking** wait on libtorrent's network thread; call them
//! off an async runtime (`spawn_blocking`). Everything else is served from the
//! shim's caches or only queues a request, and returns at once.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;

use crate::LtError;

#[repr(C)]
struct RawErr {
    code: c_int,
    message: [c_char; 256],
}

impl RawErr {
    fn new() -> Self {
        Self { code: 0, message: [0; 256] }
    }

    fn into_error(self, fallback: fn(String) -> LtError) -> LtError {
        let msg = from_buf(&self.message);
        match self.code {
            1 => LtError::NoSuchTorrent,
            2 => LtError::NoMetadata,
            5 => LtError::Timeout,
            7 => LtError::Failed(msg),
            9 => LtError::NamesDiffer(msg),
            _ => fallback(msg),
        }
    }
}

#[repr(C)]
struct RawSetting {
    name: *const c_char,
    kind: c_int,
    ival: i64,
    sval: *const c_char,
}

#[repr(C)]
struct RawAdd {
    torrent: *const u8,
    torrent_len: usize,
    magnet: *const c_char,
    resume: *const u8,
    resume_len: usize,
    save_path: *const c_char,
    file_prios: *const u8,
    nprios: usize,
    flags: u64,
    peers: *const *const c_char,
    npeers: usize,
    trackers: *const *const c_char,
    tracker_tiers: *const c_int,
    ntrackers: usize,
    url_seeds: *const *const c_char,
    nseeds: usize,
    download_limit: c_int,
    upload_limit: c_int,
    max_connections: c_int,
    max_uploads: c_int,
    uploaded_before: i64,
    renamed_index: *const c_int,
    renamed_path: *const *const c_char,
    nrenamed: usize,
    expect_names: *const *const c_char,
    nexpect: usize,
}

#[repr(C)]
struct RawStatus {
    state: c_int,
    paused: c_int,
    finished: c_int,
    seeding: c_int,
    has_metadata: c_int,
    flushed: c_int,
    moving_storage: c_int,
    tflags: c_int,
    total_wanted: i64,
    total_wanted_done: i64,
    total_done: i64,
    total: i64,
    all_time_download: i64,
    all_time_upload: i64,
    total_failed_bytes: i64,
    total_redundant_bytes: i64,
    net_verified: i64,
    net_failed: i64,
    download_payload_rate: c_int,
    upload_payload_rate: c_int,
    num_peers: c_int,
    num_seeds: c_int,
    num_complete: c_int,
    num_incomplete: c_int,
    list_seeds: c_int,
    list_peers: c_int,
    connect_candidates: c_int,
    progress_ppm: c_int,
    distributed_copies: f32,
    next_announce_ms: i64,
    seeding_secs: i64,
    active_secs: i64,
    resume_gen: i64,
    session_upload: i64,
    session_download: i64,
    error_code: c_int,
    error: [c_char; 256],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawPeer {
    remote: [c_char; 64],
    local: [c_char; 64],
    client: [c_char; 64],
    total_download: i64,
    total_upload: i64,
    payload_down_rate: c_int,
    payload_up_rate: c_int,
    flags: u32,
    source: u32,
    progress_ppm: c_int,
    hashfails: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawTracker {
    url: [c_char; 4096],
    url_cut: c_int,
    tier: c_int,
    fails: c_int,
    verified: c_int,
    updating: c_int,
    start_sent: c_int,
    complete_sent: c_int,
    next_announce_s: i64,
    min_announce_s: i64,
    scrape_complete: c_int,
    scrape_incomplete: c_int,
    scrape_downloaded: c_int,
    source: c_int,
    message: [c_char; 256],
    last_error: [c_char; 256],
    ok_endpoints: c_int,
    failing_endpoints: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawAdapter {
    local_ip: [c_char; 48],
    verified: i64,
    failed: i64,
    redundant: i64,
    connections: c_int,
    download_rate: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawFile {
    path: *mut c_char,
    size: i64,
    pad: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawEvent {
    kind: c_int,
    id: i64,
    a: i64,
    b: i64,
    text: [c_char; 256],
}

#[repr(C)]
struct RawRange {
    first: [u8; 16],
    last: [u8; 16],
    v6: c_int,
    blocked: c_int,
}

#[repr(C)]
struct RawCreate {
    root: *const c_char,
    piece_size: c_int,
    v1_only: c_int,
    v2_only: c_int,
    private_flag: c_int,
    trackers: *const *const c_char,
    tracker_tiers: *const c_int,
    ntrackers: usize,
    url_seeds: *const *const c_char,
    nseeds: usize,
    comment: *const c_char,
    creator: *const c_char,
    progress_pieces: *mut i64,
    total_pieces: *mut i64,
    cancel: *const c_int,
}

extern "C" {
    fn vg_lt_version() -> *const c_char;
    fn vg_lt_free(p: *mut c_void);
    fn vg_lt_session_new(items: *const RawSetting, n: usize, state: *const u8, state_len: usize, ranges: *const RawRange, nranges: usize, err: *mut RawErr) -> *mut c_void;
    fn vg_lt_session_free(s: *mut c_void);
    fn vg_lt_apply_settings(s: *mut c_void, items: *const RawSetting, n: usize, err: *mut RawErr) -> c_int;
    fn vg_lt_session_state(s: *mut c_void, len: *mut usize, err: *mut RawErr) -> *mut u8;
    fn vg_lt_listen_port(s: *mut c_void) -> c_int;
    fn vg_lt_set_interfaces(s: *mut c_void, listen: *const c_char, outgoing: *const c_char, reconnect: c_int) -> c_int;
    fn vg_lt_set_ip_filter(s: *mut c_void, r: *const RawRange, n: usize, err: *mut RawErr) -> c_int;
    fn vg_lt_setting_int(s: *mut c_void, name: *const c_char, out: *mut i64) -> c_int;
    fn vg_lt_torrent_counts(s: *mut c_void, id: i64, max_conns: *mut c_int, max_uploads: *mut c_int) -> c_int;
    fn vg_lt_torrent_rates(s: *mut c_void, id: i64, down: *mut c_int, up: *mut c_int) -> c_int;
    fn vg_lt_add(s: *mut c_void, add: *const RawAdd, err: *mut RawErr) -> i64;
    fn vg_lt_status_get(s: *mut c_void, id: i64, out: *mut RawStatus) -> c_int;
    fn vg_lt_file_progress(s: *mut c_void, id: i64, out: *mut i64, cap: c_int) -> c_int;
    fn vg_lt_adapters(s: *mut c_void, id: i64, count: *mut usize) -> *mut RawAdapter;
    fn vg_lt_events(s: *mut c_void, out: *mut RawEvent, cap: c_int) -> c_int;
    fn vg_lt_peers(s: *mut c_void, id: i64, count: *mut usize) -> *mut RawPeer;
    fn vg_lt_trackers(s: *mut c_void, id: i64, count: *mut usize) -> *mut RawTracker;
    fn vg_lt_replace_trackers(s: *mut c_void, id: i64, urls: *const *const c_char, tiers: *const c_int, n: usize, err: *mut RawErr) -> c_int;
    fn vg_lt_op(s: *mut c_void, id: i64, op: c_int, arg: c_int, arg2: c_int) -> c_int;
    fn vg_lt_remove(s: *mut c_void, id: i64, delete_files: c_int) -> c_int;
    fn vg_lt_set_tflags(s: *mut c_void, id: i64, flags: u32, mask: u32) -> c_int;
    fn vg_lt_file_priorities(s: *mut c_void, id: i64, prios: *const u8, n: usize) -> c_int;
    fn vg_lt_piece_deadlines(s: *mut c_void, id: i64, first: c_int, last: c_int, step_ms: c_int) -> c_int;
    fn vg_lt_set_torrent_limits(s: *mut c_void, id: i64, download: c_int, upload: c_int, max_conns: c_int, max_uploads: c_int) -> c_int;
    fn vg_lt_connect_peer(s: *mut c_void, id: i64, endpoint: *const c_char) -> c_int;
    fn vg_lt_rename_file(s: *mut c_void, id: i64, file: c_int, new_name: *const c_char) -> c_int;
    fn vg_lt_move_storage(s: *mut c_void, id: i64, path: *const c_char) -> c_int;
    fn vg_lt_url_seed(s: *mut c_void, id: i64, url: *const c_char, add: c_int) -> c_int;
    fn vg_lt_url_seeds(s: *mut c_void, id: i64) -> *mut c_char;
    fn vg_lt_bytes(s: *mut c_void, id: i64, which_resume: c_int, len: *mut usize) -> *mut u8;
    fn vg_lt_torrent_from_resume(resume: *const u8, resume_len: usize, len: *mut usize, err: *mut RawErr) -> *mut u8;
    fn vg_lt_info_hashes(s: *mut c_void, id: i64, v1: *mut u8, v2: *mut u8, has_v1: *mut c_int, has_v2: *mut c_int) -> c_int;
    fn vg_lt_files(s: *mut c_void, id: i64, count: *mut usize) -> *mut RawFile;
    fn vg_lt_free_files(f: *mut RawFile, n: usize);
    fn vg_lt_pieces(s: *mut c_void, id: i64, state: *mut u8, avail: *mut c_int, cap: c_int) -> c_int;
    fn vg_lt_file_span(s: *mut c_void, id: i64, file: c_int, offset: *mut i64, size: *mut i64, piece_len: *mut c_int, pieces: *mut c_int) -> c_int;
    fn vg_lt_read_piece(s: *mut c_void, id: i64, piece: c_int, out: *mut u8, cap: usize, timeout_ms: c_int, err: *mut RawErr) -> i64;
    fn vg_lt_create(c: *const RawCreate, len: *mut usize, err: *mut RawErr) -> *mut u8;
    fn vg_lt_parse_torrent(buf: *const u8, n: usize, v1: *mut u8, v2: *mut u8, has_v1: *mut c_int, has_v2: *mut c_int, files: *mut i64, total: *mut i64, err: *mut RawErr) -> c_int;
}

const OP_PAUSE: c_int = 1;
const OP_RESUME: c_int = 2;
const OP_RECHECK: c_int = 3;
const OP_CLEAR_ERROR: c_int = 4;
const OP_FLUSH: c_int = 5;
const OP_SAVE_RESUME: c_int = 6;
const OP_REANNOUNCE: c_int = 7;
const OP_SCRAPE: c_int = 8;
const OP_CLEAR_DEADLINES: c_int = 9;
const OP_DHT_ANNOUNCE: c_int = 10;

/// The longest one piece is waited for when it is read back.
const READ_PIECE_WAIT_MS: c_int = 10_000;

/// libtorrent's version, e.g. "2.1.2.0".
pub fn version() -> String {
    // SAFETY: the shim returns a pointer to a static NUL-terminated string.
    unsafe { CStr::from_ptr(vg_lt_version()) }.to_string_lossy().into_owned()
}

/// One session setting, by libtorrent's name (`settings_pack`).
#[derive(Clone, PartialEq, Eq)]
pub enum Setting {
    Int(&'static str, i64),
    Bool(&'static str, bool),
    Str(&'static str, String),
}

impl std::fmt::Debug for Setting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Int(n, v) => write!(f, "{n}={v}"),
            Self::Bool(n, v) => write!(f, "{n}={v}"),
            // An account is never printed.
            Self::Str(n, _) if n.contains("password") || n.contains("username") => write!(f, "{n}=<hidden>"),
            Self::Str(n, v) => write!(f, "{n}={v:?}"),
        }
    }
}

impl Setting {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Int(n, _) | Self::Bool(n, _) | Self::Str(n, _) => n,
        }
    }
}

/// How a session starts: the common settings, built into [`Setting`]s by
/// [`LtConfig::settings`]. Anything else can be added with `extra`.
#[derive(Debug, Clone)]
pub struct LtConfig {
    /// Addresses to listen on (port 0: any). Trackers are announced from each.
    /// Empty with no proxy: libtorrent's default (every interface).
    pub listen: Vec<SocketAddr>,
    /// Addresses new peer connections leave from, in turn; one listed twice
    /// gets twice the share. Empty: Windows' own route.
    pub outgoing: Vec<IpAddr>,
    pub dht: bool,
    pub local_discovery: bool,
    /// UPnP and NAT-PMP/PCP.
    pub port_mapping: bool,
    /// Seconds before a peer that was connected may be dialled again. Kept
    /// short so a reconnect after an adapter change happens at once.
    pub min_reconnect_secs: u32,
    /// Everything through this SOCKS5 proxy (strict: see `strict_proxy`).
    pub socks5: Option<Socks5>,
    pub download_bps: Option<u64>,
    pub upload_bps: Option<u64>,
    pub user_agent: String,
    /// Allow several connections to one address. Off for real swarms;
    /// tests turn it on because their peers all live on 127.0.0.1.
    pub multiple_connections_per_ip: bool,
    /// uTP. Off for Multi-WAN: libtorrent sends outgoing uTP from a listen
    /// socket of its choosing and ignores `outgoing`. Measured in G3c.
    pub utp: bool,
    /// Accept incoming peers at all.
    pub incoming: bool,
    /// Attribute verified bytes to the local address they came over (costs
    /// one alert per block; Multi-WAN only).
    pub account_blocks: bool,
    /// How files are read and written. Fixed for the session's life.
    pub disk_io: DiskIo,
    /// Peer connection encryption (BitTorrent's message stream encryption).
    pub encryption: Encryption,
    /// Peer connections the session keeps open at most, over all its
    /// torrents (`None`: libtorrent's own, 200).
    pub connections_limit: Option<u32>,
    /// Peers the session uploads to at once, over all its torrents (`None`:
    /// libtorrent's own, 8).
    pub upload_slots: Option<u32>,
    pub extra: Vec<Setting>,
}

/// Peer connection encryption, VoltGet's three choices over libtorrent's
/// four settings. It hides what is being exchanged from a casual observer of
/// the line; it is not anonymity, and it says nothing about who the peer is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Encryption {
    /// Encrypted or plain, whichever the peer prefers, both ways (libtorrent's
    /// own default: every peer can be reached).
    #[default]
    Allow,
    /// Both offered, the encrypted stream chosen whenever the peer can.
    Prefer,
    /// Encrypted only, in and out: a peer that cannot encrypt is never
    /// connected. Fewer peers.
    Require,
}

impl Encryption {
    /// libtorrent's settings for it: `out_enc_policy`, `in_enc_policy`
    /// (0 forced, 1 enabled), `allowed_enc_level` (2 RC4 only, 3 both) and
    /// `prefer_rc4`.
    pub fn settings(self) -> [Setting; 4] {
        use Setting::{Bool, Int};
        let (policy, level, prefer) = match self {
            Self::Allow => (1, 3, false),
            Self::Prefer => (1, 3, true),
            Self::Require => (0, 2, true),
        };
        [Int("out_enc_policy", policy), Int("in_enc_policy", policy), Int("allowed_enc_level", level), Bool("prefer_rc4", prefer)]
    }
}

/// libtorrent's disk back end.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DiskIo {
    /// libtorrent's own default for the platform.
    #[default]
    Default,
    /// Memory-mapped files.
    Mmap,
    /// pread/pwrite, with libtorrent's own write cache.
    Pread,
    /// Plain POSIX-style reads and writes.
    Posix,
}

impl DiskIo {
    fn name(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::Mmap => Some("mmap"),
            Self::Pread => Some("pread"),
            Self::Posix => Some("posix"),
        }
    }
}

/// A SOCKS5 proxy, with its account if it has one.
#[derive(Clone, PartialEq, Eq)]
pub struct Socks5 {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl std::fmt::Debug for Socks5 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the password, nor the account name.
        f.debug_struct("Socks5")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("account", &self.username.is_some())
            .finish()
    }
}

impl Default for LtConfig {
    fn default() -> Self {
        Self {
            listen: Vec::new(),
            outgoing: Vec::new(),
            dht: false,
            local_discovery: false,
            port_mapping: false,
            min_reconnect_secs: 1,
            socks5: None,
            download_bps: None,
            upload_bps: None,
            user_agent: String::new(),
            multiple_connections_per_ip: false,
            utp: false,
            incoming: true,
            account_blocks: false,
            disk_io: DiskIo::Default,
            encryption: Encryption::Allow,
            connections_limit: None,
            upload_slots: None,
            extra: Vec::new(),
        }
    }
}

fn rate(v: u64) -> i64 {
    i64::try_from(v.min(i32::MAX as u64)).unwrap_or(i64::from(i32::MAX))
}

impl LtConfig {
    /// The settings this configuration means. The alert mask, the queue
    /// behaviour and the privacy rules are fixed here, not left to defaults.
    pub fn settings(&self) -> Vec<Setting> {
        use Setting::*;
        let proxied = self.socks5.is_some();
        let mut s = vec![
            Bool("enable_dht", self.dht && !proxied),
            Bool("enable_lsd", self.local_discovery && !proxied),
            Bool("enable_upnp", self.port_mapping && !proxied),
            Bool("enable_natpmp", self.port_mapping && !proxied),
            Int("min_reconnect_time", i64::from(self.min_reconnect_secs)),
            Int("download_rate_limit", self.download_bps.map(rate).unwrap_or(0)),
            Int("upload_rate_limit", self.upload_bps.map(rate).unwrap_or(0)),
            Bool("allow_multiple_connections_per_ip", self.multiple_connections_per_ip),
            Bool("enable_outgoing_utp", self.utp && !proxied),
            Bool("enable_incoming_utp", self.utp && !proxied && self.incoming),
            Bool("enable_incoming_tcp", self.incoming && !proxied),
            // error | peer | port_mapping | storage | tracker | status | ip_block | performance_warning
            Int("alert_mask", alert_mask(self.account_blocks)),
            Int("alert_queue_size", 100_000),
            // A tracker that answers `interval 0` is not hammered.
            Int("min_announce_interval", 300),
            // VoltGet's queue decides what runs.
            Int("active_downloads", -1),
            Int("active_seeds", -1),
            Int("active_limit", -1),
            Int("active_checking", 2),
            // Stopped announces are sent, briefly, on shutdown.
            Int("stop_tracker_timeout", 2),
            // Every tracker is asked, not one tier at a time: a dead first
            // tracker must not hold up the others.
            Bool("announce_to_all_tiers", true),
            Bool("announce_to_all_trackers", true),
            // A web seed whose data fails its hash is dropped, not asked again
            // (libtorrent's default, said here so it never changes under us).
            Bool("ban_web_seeds", true),
            // Never call a service on this computer's own network with a query
            // a torrent chose (a web seed or tracker address): libtorrent's
            // SSRF guard, on by default, said here too.
            Bool("ssrf_mitigation", true),
            // An IP filter covers trackers as well as peers (libtorrent's
            // default, said here so it never changes under us).
            Bool("apply_ip_filter_to_trackers", true),
            // After a piece fails its hash check, the peers that sent it may
            // only fill whole pieces on their own: a liar is then caught alone
            // (libtorrent's default, said here so it never changes under us).
            Bool("use_parole_mode", true),
        ];
        if !self.user_agent.is_empty() {
            s.push(Str("user_agent", self.user_agent.clone()));
        }
        if !self.listen.is_empty() {
            s.push(Str("listen_interfaces", listen_list(&self.listen)));
        } else if !self.incoming {
            // Nothing to accept: listen on loopback only, an ephemeral port
            // nobody outside can reach.
            s.push(Str("listen_interfaces", "127.0.0.1:0".into()));
        }
        if !self.outgoing.is_empty() {
            s.push(Str("outgoing_interfaces", outgoing_list(&self.outgoing)));
        }
        if let Some(p) = &self.socks5 {
            let account = p.username.as_ref().is_some_and(|u| !u.is_empty());
            s.extend([
                Int("proxy_type", if account { 3 } else { 2 }), // settings_pack::socks5_pw = 3, socks5 = 2
                Str("proxy_hostname", p.host.clone()),
                Int("proxy_port", i64::from(p.port)),
                Str("proxy_username", p.username.clone().unwrap_or_default()),
                Str("proxy_password", p.password.clone().unwrap_or_default()),
                // Host names go to the proxy, never to this computer's resolver.
                Bool("proxy_hostnames", true),
                Bool("proxy_peer_connections", true),
                Bool("proxy_tracker_connections", true),
                // No local addresses in announces; a generic client name.
                Bool("anonymous_mode", true),
            ]);
        }
        if let Some(d) = self.disk_io.name() {
            s.push(Str("vg_disk_io", d.into()));
        }
        s.extend(self.encryption.settings());
        s.extend(count_settings(self.connections_limit, self.upload_slots));
        s.extend(self.extra.iter().cloned());
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value<'a>(s: &'a [Setting], name: &str) -> Option<&'a Setting> {
        s.iter().rev().find(|x| x.name() == name)
    }

    #[test]
    fn a_proxied_session_sends_nothing_around_the_proxy() {
        let c = LtConfig {
            dht: true,
            local_discovery: true,
            port_mapping: true,
            utp: true,
            incoming: true,
            socks5: Some(Socks5 { host: "127.0.0.1".into(), port: 1080, username: Some("u".into()), password: Some("p".into()) }),
            ..Default::default()
        };
        let s = c.settings();
        for off in ["enable_dht", "enable_lsd", "enable_upnp", "enable_natpmp", "enable_outgoing_utp", "enable_incoming_utp", "enable_incoming_tcp"] {
            assert_eq!(value(&s, off), Some(&Setting::Bool(off, false)), "{off} must be off through a proxy");
        }
        for on in ["proxy_hostnames", "proxy_peer_connections", "proxy_tracker_connections", "anonymous_mode"] {
            assert_eq!(value(&s, on), Some(&Setting::Bool(on, true)), "{on} must be on through a proxy");
        }
        assert_eq!(value(&s, "proxy_type"), Some(&Setting::Int("proxy_type", 3)), "an account means socks5_pw (3)");
        let anon = LtConfig { socks5: Some(Socks5 { host: "h".into(), port: 1, username: None, password: None }), ..Default::default() };
        assert_eq!(value(&anon.settings(), "proxy_type"), Some(&Setting::Int("proxy_type", 2)), "no account: socks5 (2)");
        assert!(!format!("{s:?}").contains("=\"p\""), "the password never in a log");
    }

    #[test]
    fn a_lying_web_seed_is_dropped_and_no_local_service_is_called_with_a_chosen_query() {
        for c in [LtConfig::default(), LtConfig { socks5: Some(Socks5 { host: "h".into(), port: 1, username: None, password: None }), ..Default::default() }] {
            let s = c.settings();
            assert_eq!(value(&s, "ban_web_seeds"), Some(&Setting::Bool("ban_web_seeds", true)));
            assert_eq!(value(&s, "ssrf_mitigation"), Some(&Setting::Bool("ssrf_mitigation", true)));
        }
    }

    #[test]
    fn a_peer_that_sent_a_bad_piece_is_put_on_parole() {
        assert_eq!(value(&LtConfig::default().settings(), "use_parole_mode"), Some(&Setting::Bool("use_parole_mode", true)));
    }

    #[test]
    fn each_encryption_choice_is_libtorrents_four_settings() {
        let at = |e: Encryption, name: &str| value(&LtConfig { encryption: e, ..Default::default() }.settings(), name).cloned();
        use Setting::{Bool, Int};
        assert_eq!(at(Encryption::Allow, "out_enc_policy"), Some(Int("out_enc_policy", 1)));
        assert_eq!(at(Encryption::Allow, "allowed_enc_level"), Some(Int("allowed_enc_level", 3)));
        assert_eq!(at(Encryption::Allow, "prefer_rc4"), Some(Bool("prefer_rc4", false)));
        assert_eq!(at(Encryption::Prefer, "in_enc_policy"), Some(Int("in_enc_policy", 1)));
        assert_eq!(at(Encryption::Prefer, "prefer_rc4"), Some(Bool("prefer_rc4", true)));
        for name in ["out_enc_policy", "in_enc_policy"] {
            assert_eq!(at(Encryption::Require, name), Some(Int(name, 0)), "{name}: forced");
        }
        assert_eq!(at(Encryption::Require, "allowed_enc_level"), Some(Int("allowed_enc_level", 2)), "the encrypted stream only");
        // Through a proxy, the same choice holds.
        let proxied = LtConfig { encryption: Encryption::Require, socks5: Some(Socks5 { host: "h".into(), port: 1, username: None, password: None }), ..Default::default() };
        assert_eq!(value(&proxied.settings(), "out_enc_policy"), Some(&Int("out_enc_policy", 0)));
    }

    #[test]
    fn every_session_asks_every_tracker_and_never_floods_one() {
        let s = LtConfig::default().settings();
        assert_eq!(value(&s, "min_announce_interval"), Some(&Setting::Int("min_announce_interval", 300)));
        assert_eq!(value(&s, "announce_to_all_tiers"), Some(&Setting::Bool("announce_to_all_tiers", true)));
        assert_eq!(value(&s, "active_downloads"), Some(&Setting::Int("active_downloads", -1)), "VoltGet's queue decides");
    }
}

/// The alerts VoltGet listens to.
pub fn alert_mask(blocks: bool) -> i64 {
    let error = 1 << 0;
    let peer = 1 << 1;
    let port_mapping = 1 << 2;
    let storage = 1 << 3;
    let tracker = 1 << 4;
    let status = 1 << 6;
    let ip_block = 1 << 8;
    let performance = 1 << 9;
    let piece_progress = 1 << 22;
    let block_progress = 1 << 24;
    let mut m = error | peer | port_mapping | storage | tracker | status | ip_block | performance | piece_progress;
    if blocks {
        m |= block_progress;
    }
    m
}

/// A torrent's v1 and v2 identities, whichever it has.
pub type Identities = (Option<[u8; 20]>, Option<[u8; 32]>);

/// A torrent in the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LtId(pub i64);

/// What to add.
#[derive(Debug, Default)]
pub struct LtAdd<'a> {
    pub torrent: Option<&'a [u8]>,
    pub magnet: Option<&'a str>,
    /// Resume data saved earlier; it carries the torrent itself.
    pub resume: Option<&'a [u8]>,
    pub save_path: Option<&'a Path>,
    /// Per file: 0 skip, 1–7 priority (4 is normal). Empty: every file at 4.
    pub file_priorities: Vec<u8>,
    pub paused: bool,
    /// Share what it has without fetching anything.
    pub upload_mode: bool,
    pub sequential: bool,
    pub super_seeding: bool,
    pub share_mode: bool,
    /// For a private torrent: no DHT, no peer exchange, no local discovery
    /// (libtorrent already refuses them for private torrents; this says so too).
    pub private: bool,
    pub peers: Vec<SocketAddr>,
    /// Trackers besides the torrent's own, with their tier (0 when absent).
    pub trackers: Vec<String>,
    pub tracker_tiers: Vec<u8>,
    pub url_seeds: Vec<String>,
    pub download_bps: Option<u64>,
    pub upload_bps: Option<u64>,
    pub max_connections: Option<u32>,
    pub max_uploads: Option<u32>,
    /// A multi-file torrent's files go straight into `save_path`, without
    /// the folder libtorrent would add for the torrent's name.
    pub flatten_root: bool,
    /// Attribute verified bytes per local address.
    pub account_blocks: bool,
    /// `trackers` replace the torrent's own (a strict proxy, or none at all).
    pub only_given_trackers: bool,
    /// The all-time upload total, used when there is no resume data.
    pub uploaded_before: u64,
    /// Files the user renamed: index and path relative to the save path
    /// ('/'-separated). Applied over everything else, resume data included.
    pub renamed: Vec<(usize, String)>,
    /// Where the caller expects each file on disk, by index: its path below
    /// the save path ('/'-separated), or empty for padding. A torrent any of
    /// whose files libtorrent would write somewhere else -- after its own
    /// sanitising, its renaming of duplicates, `flatten_root`, resume data
    /// and `renamed` -- or that it pads differently, is refused with
    /// [`LtError::NamesDiffer`] before the session is given it, so nothing
    /// of it is ever written. Empty: no such check (a seed's own session).
    pub expect_names: Vec<String>,
}

/// libtorrent's state for a torrent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LtState {
    CheckingFiles,
    DownloadingMetadata,
    Downloading,
    Finished,
    Seeding,
    CheckingResumeData,
    Other(i32),
}

impl LtState {
    fn from_raw(v: c_int) -> Self {
        // libtorrent::torrent_status::state_t (2.x): 0 is unused.
        match v {
            1 => Self::CheckingFiles,
            2 => Self::DownloadingMetadata,
            3 => Self::Downloading,
            4 => Self::Finished,
            5 => Self::Seeding,
            7 => Self::CheckingResumeData,
            other => Self::Other(other),
        }
    }

    pub fn checking(self) -> bool {
        matches!(self, Self::CheckingFiles | Self::CheckingResumeData)
    }
}

/// Flags that can change while a torrent runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TFlags {
    pub sequential: bool,
    pub super_seeding: bool,
    pub share_mode: bool,
    pub upload_mode: bool,
    /// Read only, from the status: the torrent may not use the DHT, peer
    /// exchange or local discovery. `set_flags` leaves them as they are.
    pub no_dht: bool,
    pub no_pex: bool,
    pub no_lsd: bool,
}

impl TFlags {
    fn bits(self) -> u32 {
        u32::from(self.sequential) | u32::from(self.super_seeding) << 1 | u32::from(self.share_mode) << 2 | u32::from(self.upload_mode) << 3
    }

    fn from_bits(b: c_int) -> Self {
        Self {
            sequential: b & 1 != 0,
            super_seeding: b & 2 != 0,
            share_mode: b & 4 != 0,
            upload_mode: b & 8 != 0,
            no_dht: b & 16 != 0,
            no_pex: b & 32 != 0,
            no_lsd: b & 64 != 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LtStatus {
    pub state: LtState,
    pub paused: bool,
    pub finished: bool,
    pub seeding: bool,
    pub has_metadata: bool,
    /// A flush asked for with [`LtSession::flush`] has finished.
    pub flushed: bool,
    pub moving_storage: bool,
    pub flags: TFlags,
    pub total_wanted: u64,
    pub total_wanted_done: u64,
    pub total_done: u64,
    pub total: u64,
    pub downloaded: u64,
    pub uploaded: u64,
    pub failed_bytes: u64,
    pub redundant_bytes: u64,
    /// Bytes of pieces downloaded (not read from disk) and verified, this session.
    pub net_verified: u64,
    pub net_failed: u64,
    pub download_bps: u64,
    pub upload_bps: u64,
    pub peers: u32,
    pub seeds: u32,
    /// What trackers report about the swarm (-1: unknown).
    pub scrape_complete: i32,
    pub scrape_incomplete: i32,
    pub list_seeds: u32,
    pub list_peers: u32,
    pub connect_candidates: u32,
    pub progress_ppm: u32,
    pub distributed_copies: f32,
    pub next_announce_ms: i64,
    pub seeding_secs: u64,
    pub active_secs: u64,
    pub resume_gen: i64,
    /// Payload sent and received since the torrent was added to this session.
    pub session_upload: u64,
    pub session_download: u64,
    pub error_code: i32,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LtPeer {
    pub remote: Option<SocketAddr>,
    /// The local end of the connection: which adapter it uses.
    pub local: Option<SocketAddr>,
    pub downloaded: u64,
    pub uploaded: u64,
    pub download_bps: u64,
    pub upload_bps: u64,
    pub seed: bool,
    pub utp: bool,
    /// Encrypted (RC4) or obfuscated handshake with plaintext payload.
    pub rc4: bool,
    pub plaintext_encrypted: bool,
    pub on_parole: bool,
    pub snubbed: bool,
    pub outgoing: bool,
    pub web_seed: bool,
    pub source: u32,
    pub progress_ppm: u32,
    pub hashfails: u32,
    pub client: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LtTracker {
    pub url: String,
    pub tier: u8,
    pub fails: u32,
    pub verified: bool,
    pub updating: bool,
    pub start_sent: bool,
    pub complete_sent: bool,
    pub next_announce_secs: Option<u64>,
    pub min_announce_secs: Option<u64>,
    pub scrape_complete: Option<u32>,
    pub scrape_incomplete: Option<u32>,
    pub scrape_downloaded: Option<u32>,
    pub source: u8,
    /// A warning from an endpoint that announced fine.
    pub message: String,
    /// Why an endpoint is failing.
    pub last_error: String,
    /// libtorrent announces once per listen endpoint (IPv4, IPv6, each
    /// adapter): how many announced fine, and how many are failing now. One
    /// that cannot reach the tracker (IPv6 to an IPv4 address) fails while
    /// another works.
    pub ok_endpoints: u32,
    pub failing_endpoints: u32,
}

/// What came over one local address: verified bytes (exact: blocks of pieces
/// that passed their hash), bytes of pieces that failed, and now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LtAdapter {
    pub local: Option<IpAddr>,
    pub verified: u64,
    pub failed: u64,
    pub connections: u32,
    pub download_bps: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LtFile {
    pub path: String,
    pub size: u64,
    pub pad: bool,
}

/// Something that happened, drained with [`LtSession::events`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LtEvent {
    Metadata(LtId),
    Finished(LtId),
    Flushed(LtId),
    Error { id: LtId, code: i64, file: bool, message: String },
    StorageMoved { id: LtId, path: String },
    StorageMoveFailed { id: LtId, code: i64, message: String },
    FileRenamed { id: LtId, file: usize, name: String },
    FileRenameFailed { id: LtId, file: usize, message: String },
    ResumeSaved { id: LtId, generation: i64 },
    ResumeFailed { id: LtId, message: String },
    HashFailed { id: LtId, piece: u32 },
    PeerBanned { id: LtId, peer: String },
    PeerBlocked { id: LtId, reason: i64 },
    AlertsDropped(u64),
    /// A tracker failed; `url` may hold a passkey: never log it.
    TrackerError { id: LtId, url: String, times_in_row: i64 },
    TrackerReply { id: LtId, url: String, peers: i64 },
    ScrapeReply { id: LtId, url: String, complete: i64, incomplete: i64 },
    ScrapeFailed { id: LtId, url: String },
    PortMapped { transport: i64, external_port: i64 },
    PortMapError { transport: i64, message: String },
    Checked(LtId),
    ListenFailed { port: i64, message: String },
    WebSeedError { id: LtId, url: String, message: i64 },
    FilePriorities { id: LtId, error: i64 },
    EventsDropped(u64),
    Other(i32),
}

/// One rule of an IP filter: every address from `first` to `last` (inclusive)
/// blocked or allowed. Later rules override earlier ones where they overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpRange {
    pub first: IpAddr,
    pub last: IpAddr,
    pub blocked: bool,
}

/// One libtorrent session. Dropping it closes the session (deterministically:
/// see [`LtSession::close`]).
pub struct LtSession {
    raw: *mut c_void,
}

// SAFETY: every shim entry point is thread-safe (it locks its own state and
// libtorrent's session API is thread-safe), and the pointer is owned here.
unsafe impl Send for LtSession {}
unsafe impl Sync for LtSession {}

/// libtorrent's settings for a session's connection limit and upload slots
/// (each only when set; a limit of 0 reads as none).
pub fn count_settings(connections: Option<u32>, slots: Option<u32>) -> Vec<Setting> {
    let mut s = Vec::new();
    if let Some(c) = connections {
        s.push(Setting::Int("connections_limit", i64::from(c.max(2))));
    }
    if let Some(u) = slots {
        s.push(Setting::Int("unchoke_slots_limit", i64::from(u.max(1))));
    }
    s
}

fn raw_ranges(ranges: &[IpRange]) -> Result<Vec<RawRange>, LtError> {
    let mut raw = Vec::with_capacity(ranges.len());
    for r in ranges {
        let mut x = RawRange { first: [0; 16], last: [0; 16], v6: 0, blocked: c_int::from(r.blocked) };
        match (r.first, r.last) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                x.first[..4].copy_from_slice(&a.octets());
                x.last[..4].copy_from_slice(&b.octets());
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                x.v6 = 1;
                x.first.copy_from_slice(&a.octets());
                x.last.copy_from_slice(&b.octets());
            }
            _ => return Err(LtError::Failed("a range must not mix IPv4 and IPv6".into())),
        }
        raw.push(x);
    }
    Ok(raw)
}

fn cstr(s: &str) -> CString {
    CString::new(s.replace('\0', "")).expect("NULs removed")
}

fn from_buf(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn crate_rate(v: Option<u64>) -> c_int {
    v.map(|v| c_int::try_from(v).unwrap_or(c_int::MAX)).unwrap_or(0)
}

/// Take ownership of a shim-allocated array of `n` items.
fn take_array<T: Copy>(p: *mut T, n: usize) -> Vec<T> {
    if p.is_null() {
        return Vec::new();
    }
    // SAFETY: the shim allocated `p` with at least `n` initialised items (calloc);
    // it is freed exactly once, here.
    let v = unsafe { std::slice::from_raw_parts(p, n) }.to_vec();
    unsafe { vg_lt_free(p.cast()) };
    v
}

fn take_bytes(p: *mut u8, n: usize) -> Option<Vec<u8>> {
    if p.is_null() {
        return None;
    }
    Some(take_array(p, n))
}

fn take_cstr(p: *mut c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: the shim allocated a NUL-terminated string; freed exactly once.
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    unsafe { vg_lt_free(p.cast()) };
    Some(s)
}

/// `listen_interfaces`: "ip:port" pairs, IPv6 in brackets.
pub fn listen_list(listen: &[SocketAddr]) -> String {
    listen.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(",")
}

/// `outgoing_interfaces`: addresses without ports or brackets.
pub fn outgoing_list(outgoing: &[IpAddr]) -> String {
    outgoing.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(",")
}

struct RawSettings {
    _names: Vec<CString>,
    _strs: Vec<CString>,
    items: Vec<RawSetting>,
}

fn raw_settings(settings: &[Setting]) -> RawSettings {
    let mut names = Vec::with_capacity(settings.len());
    let mut strs = Vec::new();
    let mut items = Vec::with_capacity(settings.len());
    for s in settings {
        let name = cstr(s.name());
        let (kind, ival, sval) = match s {
            Setting::Int(_, v) => (0, *v, std::ptr::null()),
            Setting::Bool(_, v) => (1, i64::from(*v), std::ptr::null()),
            Setting::Str(_, v) => {
                let c = cstr(v);
                let p = c.as_ptr();
                strs.push(c);
                (2, 0, p)
            }
        };
        items.push(RawSetting { name: name.as_ptr(), kind, ival, sval });
        names.push(name);
    }
    RawSettings { _names: names, _strs: strs, items }
}

impl LtSession {
    /// Start a session from a configuration.
    ///
    /// A session pinned to particular addresses (listening on one) must also
    /// be told which addresses its connections leave from: an empty outgoing
    /// list there would let Windows choose the route (G3).
    pub fn start(config: &LtConfig) -> Result<Self, LtError> {
        Self::start_filtered(config, &[])
    }

    /// [`Self::start`], with an IP filter in force from the first moment.
    pub fn start_filtered(config: &LtConfig, ip_filter: &[IpRange]) -> Result<Self, LtError> {
        let pinned = config.listen.iter().any(|a| !a.ip().is_unspecified());
        if pinned && config.outgoing.is_empty() {
            return Err(LtError::NoInterfaces);
        }
        Self::start_with_filter(&config.settings(), None, ip_filter)
    }

    /// Start a session from settings, and the DHT state saved last time.
    pub fn start_with(settings: &[Setting], state: Option<&[u8]>) -> Result<Self, LtError> {
        Self::start_with_filter(settings, state, &[])
    }

    /// [`Self::start_with`], with an IP filter in force from the session's
    /// first moment: no filtered peer, tracker or DHT node is ever reached,
    /// not even before a filter could be set afterwards.
    pub fn start_with_filter(settings: &[Setting], state: Option<&[u8]>, ip_filter: &[IpRange]) -> Result<Self, LtError> {
        let ranges = raw_ranges(ip_filter)?;
        let raw = raw_settings(settings);
        let mut err = RawErr::new();
        let (sp, sl) = state.map(|s| (s.as_ptr(), s.len())).unwrap_or((std::ptr::null(), 0));
        // SAFETY: every pointer outlives the call; `err` is writable.
        let s = unsafe { vg_lt_session_new(raw.items.as_ptr(), raw.items.len(), sp, sl, ranges.as_ptr(), ranges.len(), &mut err) };
        if s.is_null() {
            return Err(err.into_error(LtError::Start));
        }
        Ok(Self { raw: s })
    }

    /// Change settings while the session runs.
    pub fn apply(&self, settings: &[Setting]) -> Result<(), LtError> {
        let raw = raw_settings(settings);
        let mut err = RawErr::new();
        // SAFETY: live session; pointers outlive the call.
        match unsafe { vg_lt_apply_settings(self.raw, raw.items.as_ptr(), raw.items.len(), &mut err) } {
            0 => Ok(()),
            _ => Err(err.into_error(LtError::Failed)),
        }
    }

    /// The DHT state, to start from next time. Blocking.
    pub fn state(&self) -> Option<Vec<u8>> {
        let (mut len, mut err) = (0usize, RawErr::new());
        // SAFETY: live session; outputs writable.
        let p = unsafe { vg_lt_session_state(self.raw, &mut len, &mut err) };
        take_bytes(p, len)
    }

    pub fn listen_port(&self) -> Option<u16> {
        // SAFETY: `raw` is a live session.
        let p = unsafe { vg_lt_listen_port(self.raw) };
        u16::try_from(p).ok().filter(|p| *p != 0)
    }

    /// Change the adapters. With `reconnect`, every running torrent drops its
    /// connections and dials again under the new list — what a removed
    /// adapter needs, since libtorrent leaves existing connections alone.
    pub fn set_interfaces(&self, listen: &[SocketAddr], outgoing: &[IpAddr], reconnect: bool) -> Result<(), LtError> {
        if outgoing.is_empty() {
            return Err(LtError::NoInterfaces);
        }
        let l = cstr(&listen_list(listen));
        let o = cstr(&outgoing_list(outgoing));
        // SAFETY: live session; the strings outlive the call.
        match unsafe { vg_lt_set_interfaces(self.raw, l.as_ptr(), o.as_ptr(), c_int::from(reconnect)) } {
            0 => Ok(()),
            _ => Err(LtError::Failed("the adapter list was not applied".into())),
        }
    }

    pub fn set_limits(&self, download_bps: Option<u64>, upload_bps: Option<u64>) {
        let _ = self.apply(&[
            Setting::Int("download_rate_limit", download_bps.map(rate).unwrap_or(0)),
            Setting::Int("upload_rate_limit", upload_bps.map(rate).unwrap_or(0)),
        ]);
    }

    /// What libtorrent holds now for an int or bool setting, by name.
    pub fn setting_int(&self, name: &str) -> Option<i64> {
        let name = cstr(name);
        let mut out = 0i64;
        // SAFETY: live session; `name` and `out` outlive the call.
        (unsafe { vg_lt_setting_int(self.raw, name.as_ptr(), &mut out) } == 0).then_some(out)
    }

    /// A torrent's own connection and upload-slot limits as libtorrent holds
    /// them (`None` for unlimited).
    pub fn torrent_counts(&self, id: LtId) -> Option<(Option<u32>, Option<u32>)> {
        let (mut c, mut u) = (0 as c_int, 0 as c_int);
        // SAFETY: live session; out-pointers writable.
        if unsafe { vg_lt_torrent_counts(self.raw, id.0, &mut c, &mut u) } != 0 {
            return None;
        }
        // libtorrent reads "unlimited" as (1 << 24) - 1, or below zero.
        let limit = |v: c_int| u32::try_from(v).ok().filter(|v| *v < (1 << 24) - 1);
        Some((limit(c), limit(u)))
    }

    /// A torrent's own download and upload rate limits as libtorrent holds
    /// them (`None`: none).
    pub fn torrent_rates(&self, id: LtId) -> Option<(Option<u64>, Option<u64>)> {
        let (mut d, mut u) = (0 as c_int, 0 as c_int);
        // SAFETY: live session; out-pointers writable.
        if unsafe { vg_lt_torrent_rates(self.raw, id.0, &mut d, &mut u) } != 0 {
            return None;
        }
        let limit = |v: c_int| u64::try_from(v).ok().filter(|v| *v > 0);
        Some((limit(d), limit(u)))
    }

    /// Replace the IP filter.
    pub fn set_ip_filter(&self, ranges: &[IpRange]) -> Result<(), LtError> {
        let raw = raw_ranges(ranges)?;
        let mut err = RawErr::new();
        // SAFETY: live session; slice valid for its length.
        match unsafe { vg_lt_set_ip_filter(self.raw, raw.as_ptr(), raw.len(), &mut err) } {
            0 => Ok(()),
            _ => Err(err.into_error(LtError::Failed)),
        }
    }

    /// Add a torrent. Blocking.
    pub fn add(&self, add: LtAdd<'_>) -> Result<LtId, LtError> {
        let magnet = add.magnet.map(cstr);
        let save = add.save_path.map(|p| cstr(&p.to_string_lossy()));
        let peers: Vec<CString> = add.peers.iter().map(|p| cstr(&p.to_string())).collect();
        let peer_ptrs: Vec<*const c_char> = peers.iter().map(|p| p.as_ptr()).collect();
        let trackers: Vec<CString> = add.trackers.iter().map(|t| cstr(t)).collect();
        let tracker_ptrs: Vec<*const c_char> = trackers.iter().map(|t| t.as_ptr()).collect();
        let tiers: Vec<c_int> = (0..trackers.len()).map(|i| c_int::from(add.tracker_tiers.get(i).copied().unwrap_or(0))).collect();
        let seeds: Vec<CString> = add.url_seeds.iter().map(|t| cstr(t)).collect();
        let seed_ptrs: Vec<*const c_char> = seeds.iter().map(|t| t.as_ptr()).collect();
        let renamed_paths: Vec<CString> = add.renamed.iter().map(|(_, p)| cstr(p)).collect();
        let renamed_ptrs: Vec<*const c_char> = renamed_paths.iter().map(|p| p.as_ptr()).collect();
        let renamed_index: Vec<c_int> = add.renamed.iter().map(|(i, _)| c_int::try_from(*i).unwrap_or(c_int::MAX)).collect();
        // A NUL cannot cross to C intact, and libtorrent drops one from a name
        // itself: a name holding one could compare equal to its rewrite.
        if add.expect_names.iter().any(|n| n.contains('\0')) {
            return Err(LtError::NamesDiffer("a name VoltGet expects holds a NUL".into()));
        }
        let expected: Vec<CString> = add.expect_names.iter().map(|n| cstr(n)).collect();
        let expected_ptrs: Vec<*const c_char> = expected.iter().map(|n| n.as_ptr()).collect();
        let (t, tl) = add.torrent.map(|t| (t.as_ptr(), t.len())).unwrap_or((std::ptr::null(), 0));
        let (r, rl) = add.resume.map(|r| (r.as_ptr(), r.len())).unwrap_or((std::ptr::null(), 0));
        let mut flags = 0u64;
        for (on, bit) in [
            (add.paused, 0),
            (add.upload_mode, 1),
            (add.sequential, 2),
            (add.super_seeding, 3),
            (add.share_mode, 4),
            (add.private, 5),
            (add.private, 6),
            (add.private, 7),
            (add.flatten_root, 8),
            (add.account_blocks, 9),
            (add.only_given_trackers, 10),
        ] {
            if on {
                flags |= 1 << bit;
            }
        }
        let count = |v: Option<u32>| v.map(|v| c_int::try_from(v).unwrap_or(c_int::MAX)).unwrap_or(0);
        let raw = RawAdd {
            torrent: t,
            torrent_len: tl,
            magnet: magnet.as_ref().map_or(std::ptr::null(), |m| m.as_ptr()),
            resume: r,
            resume_len: rl,
            save_path: save.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            file_prios: add.file_priorities.as_ptr(),
            nprios: add.file_priorities.len(),
            flags,
            peers: peer_ptrs.as_ptr(),
            npeers: peer_ptrs.len(),
            trackers: tracker_ptrs.as_ptr(),
            tracker_tiers: tiers.as_ptr(),
            ntrackers: tracker_ptrs.len(),
            url_seeds: seed_ptrs.as_ptr(),
            nseeds: seed_ptrs.len(),
            download_limit: crate_rate(add.download_bps),
            upload_limit: crate_rate(add.upload_bps),
            max_connections: count(add.max_connections),
            max_uploads: count(add.max_uploads),
            uploaded_before: i64::try_from(add.uploaded_before).unwrap_or(i64::MAX),
            renamed_index: renamed_index.as_ptr(),
            renamed_path: renamed_ptrs.as_ptr(),
            nrenamed: renamed_ptrs.len(),
            expect_names: expected_ptrs.as_ptr(),
            nexpect: expected_ptrs.len(),
        };
        let mut err = RawErr::new();
        // SAFETY: every pointer in `raw` is either null with a zero length or
        // valid for its length, and outlives the call.
        let id = unsafe { vg_lt_add(self.raw, &raw, &mut err) };
        if id < 0 {
            return Err(err.into_error(LtError::Add));
        }
        Ok(LtId(id))
    }

    /// From the shim's cache (at most ~250 ms old): never waits.
    pub fn status(&self, id: LtId) -> Option<LtStatus> {
        let mut raw = std::mem::MaybeUninit::<RawStatus>::zeroed();
        // SAFETY: live session; `raw` is writable and the shim fills it on success.
        if unsafe { vg_lt_status_get(self.raw, id.0, raw.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: zero-initialised and then written by the shim; every field is plain data.
        let s = unsafe { raw.assume_init() };
        let error = from_buf(&s.error);
        let u = |v: i64| v.max(0) as u64;
        Some(LtStatus {
            state: LtState::from_raw(s.state),
            paused: s.paused != 0,
            finished: s.finished != 0,
            seeding: s.seeding != 0,
            has_metadata: s.has_metadata != 0,
            flushed: s.flushed != 0,
            moving_storage: s.moving_storage != 0,
            flags: TFlags::from_bits(s.tflags),
            total_wanted: u(s.total_wanted),
            total_wanted_done: u(s.total_wanted_done),
            total_done: u(s.total_done),
            total: u(s.total),
            downloaded: u(s.all_time_download),
            uploaded: u(s.all_time_upload),
            failed_bytes: u(s.total_failed_bytes),
            redundant_bytes: u(s.total_redundant_bytes),
            net_verified: u(s.net_verified),
            net_failed: u(s.net_failed),
            download_bps: s.download_payload_rate.max(0) as u64,
            upload_bps: s.upload_payload_rate.max(0) as u64,
            peers: s.num_peers.max(0) as u32,
            seeds: s.num_seeds.max(0) as u32,
            scrape_complete: s.num_complete,
            scrape_incomplete: s.num_incomplete,
            list_seeds: s.list_seeds.max(0) as u32,
            list_peers: s.list_peers.max(0) as u32,
            connect_candidates: s.connect_candidates.max(0) as u32,
            progress_ppm: s.progress_ppm.max(0) as u32,
            distributed_copies: s.distributed_copies,
            next_announce_ms: s.next_announce_ms,
            seeding_secs: u(s.seeding_secs),
            active_secs: u(s.active_secs),
            resume_gen: s.resume_gen,
            session_upload: u(s.session_upload),
            session_download: u(s.session_download),
            error_code: s.error_code,
            error: (!error.is_empty()).then_some(error),
        })
    }

    /// Verified bytes done per file, in the torrent's order (empty without
    /// metadata). From the cache, refreshed each second.
    pub fn file_progress(&self, id: LtId) -> Vec<u64> {
        let mut cap = 64usize;
        loop {
            let mut buf = vec![0i64; cap];
            // SAFETY: live session; `buf` is writable for `cap` entries.
            let n = unsafe { vg_lt_file_progress(self.raw, id.0, buf.as_mut_ptr(), c_int::try_from(cap).unwrap_or(c_int::MAX)) };
            if n < 0 {
                return Vec::new();
            }
            let n = n as usize;
            if n > cap {
                cap = n;
                continue;
            }
            return buf[..n].iter().map(|v| (*v).max(0) as u64).collect();
        }
    }

    /// Per local address: verified bytes so far, connections and rate now.
    /// From the cache.
    pub fn adapters(&self, id: LtId) -> Vec<LtAdapter> {
        let mut n = 0usize;
        // SAFETY: live session; `n` writable.
        let p = unsafe { vg_lt_adapters(self.raw, id.0, &mut n) };
        take_array(p, n)
            .iter()
            .map(|a| LtAdapter {
                local: from_buf(&a.local_ip).parse().ok(),
                verified: a.verified.max(0) as u64,
                failed: a.failed.max(0) as u64,
                connections: a.connections.max(0) as u32,
                download_bps: a.download_rate.max(0) as u64,
            })
            .collect()
    }

    /// Everything that happened since the last call (bounded).
    pub fn events(&self) -> Vec<LtEvent> {
        let mut out = Vec::new();
        loop {
            let mut buf: Vec<RawEvent> = Vec::with_capacity(256);
            // SAFETY: live session; the shim writes at most 256 entries.
            let n = unsafe { vg_lt_events(self.raw, buf.as_mut_ptr(), 256) };
            if n <= 0 {
                return out;
            }
            // SAFETY: the shim initialised the first `n` entries.
            unsafe { buf.set_len(n as usize) };
            out.extend(buf.iter().map(event_of));
            if n < 256 {
                return out;
            }
        }
    }

    /// The peers connected now. Blocking.
    pub fn peers(&self, id: LtId) -> Vec<LtPeer> {
        let mut n = 0usize;
        // SAFETY: live session.
        let p = unsafe { vg_lt_peers(self.raw, id.0, &mut n) };
        take_array(p, n)
            .iter()
            .map(|p| LtPeer {
                remote: from_buf(&p.remote).parse().ok(),
                local: from_buf(&p.local).parse().ok(),
                downloaded: p.total_download.max(0) as u64,
                uploaded: p.total_upload.max(0) as u64,
                download_bps: p.payload_down_rate.max(0) as u64,
                upload_bps: p.payload_up_rate.max(0) as u64,
                seed: p.flags & 1 != 0,
                utp: p.flags & 2 != 0,
                rc4: p.flags & 4 != 0,
                plaintext_encrypted: p.flags & 8 != 0,
                on_parole: p.flags & 16 != 0,
                snubbed: p.flags & 32 != 0,
                outgoing: p.flags & 256 != 0,
                web_seed: p.flags & 512 != 0,
                source: p.source,
                progress_ppm: p.progress_ppm.max(0) as u32,
                hashfails: p.hashfails.max(0) as u32,
                client: from_buf(&p.client),
            })
            .collect()
    }

    /// The torrent's trackers. Blocking.
    pub fn trackers(&self, id: LtId) -> Vec<LtTracker> {
        let mut n = 0usize;
        // SAFETY: live session.
        let p = unsafe { vg_lt_trackers(self.raw, id.0, &mut n) };
        let opt = |v: c_int| u32::try_from(v).ok();
        take_array(p, n)
            .iter()
            .map(|t| LtTracker {
                // Too long to hand over whole: nothing, which is shown as
                // hidden, rather than a part of it (TOR-D7).
                url: if t.url_cut != 0 { String::new() } else { from_buf(&t.url) },
                tier: u8::try_from(t.tier).unwrap_or(0),
                fails: t.fails.max(0) as u32,
                verified: t.verified != 0,
                updating: t.updating != 0,
                start_sent: t.start_sent != 0,
                complete_sent: t.complete_sent != 0,
                next_announce_secs: u64::try_from(t.next_announce_s).ok(),
                min_announce_secs: u64::try_from(t.min_announce_s).ok(),
                scrape_complete: opt(t.scrape_complete),
                scrape_incomplete: opt(t.scrape_incomplete),
                scrape_downloaded: opt(t.scrape_downloaded),
                source: u8::try_from(t.source).unwrap_or(0),
                message: from_buf(&t.message),
                last_error: from_buf(&t.last_error),
                ok_endpoints: t.ok_endpoints.max(0) as u32,
                failing_endpoints: t.failing_endpoints.max(0) as u32,
            })
            .collect()
    }

    /// Replace the torrent's trackers (with their tiers).
    pub fn replace_trackers(&self, id: LtId, trackers: &[(String, u8)]) -> Result<(), LtError> {
        let urls: Vec<CString> = trackers.iter().map(|(u, _)| cstr(u)).collect();
        let ptrs: Vec<*const c_char> = urls.iter().map(|u| u.as_ptr()).collect();
        let tiers: Vec<c_int> = trackers.iter().map(|(_, t)| c_int::from(*t)).collect();
        let mut err = RawErr::new();
        // SAFETY: live session; slices valid for their lengths.
        match unsafe { vg_lt_replace_trackers(self.raw, id.0, ptrs.as_ptr(), tiers.as_ptr(), ptrs.len(), &mut err) } {
            0 => Ok(()),
            _ => Err(err.into_error(LtError::Failed)),
        }
    }

    fn check(rc: c_int) -> Result<(), LtError> {
        match rc {
            0 => Ok(()),
            1 => Err(LtError::NoSuchTorrent),
            2 => Err(LtError::NoMetadata),
            other => Err(LtError::Failed(format!("libtorrent refused (code {other})"))),
        }
    }

    fn op(&self, id: LtId, op: c_int, arg: c_int, arg2: c_int) -> Result<(), LtError> {
        // SAFETY: live session.
        Self::check(unsafe { vg_lt_op(self.raw, id.0, op, arg, arg2) })
    }

    pub fn pause(&self, id: LtId) -> Result<(), LtError> {
        self.op(id, OP_PAUSE, 0, 0)
    }

    pub fn resume(&self, id: LtId) -> Result<(), LtError> {
        self.op(id, OP_RESUME, 0, 0)
    }

    /// Check every piece again from the files (libtorrent's own recheck).
    pub fn recheck(&self, id: LtId) -> Result<(), LtError> {
        self.op(id, OP_RECHECK, 0, 0)
    }

    pub fn clear_error(&self, id: LtId) -> Result<(), LtError> {
        self.op(id, OP_CLEAR_ERROR, 0, 0)
    }

    /// Ask for everything written so far to reach the disk; `flushed` in the
    /// status turns true once it has.
    pub fn flush(&self, id: LtId) -> Result<(), LtError> {
        self.op(id, OP_FLUSH, 0, 0)
    }

    /// Ask for fresh resume data (after flushing to disk); `resume_gen` in
    /// the status grows when it arrives. `only_if_modified` skips torrents
    /// with nothing new.
    pub fn request_resume(&self, id: LtId, only_if_modified: bool) -> Result<(), LtError> {
        self.op(id, OP_SAVE_RESUME, c_int::from(only_if_modified), 0)
    }

    /// Announce now: to tracker `tracker`, or to all. `ignore_min_interval`
    /// is for the user's explicit request only.
    pub fn reannounce(&self, id: LtId, tracker: Option<usize>, ignore_min_interval: bool) -> Result<(), LtError> {
        let idx = tracker.and_then(|t| c_int::try_from(t).ok()).unwrap_or(-1);
        self.op(id, OP_REANNOUNCE, idx, c_int::from(ignore_min_interval))
    }

    pub fn scrape(&self, id: LtId, tracker: Option<usize>) -> Result<(), LtError> {
        let idx = tracker.and_then(|t| c_int::try_from(t).ok()).unwrap_or(-1);
        self.op(id, OP_SCRAPE, idx, 0)
    }

    pub fn clear_deadlines(&self, id: LtId) -> Result<(), LtError> {
        self.op(id, OP_CLEAR_DEADLINES, 0, 0)
    }

    pub fn dht_announce(&self, id: LtId) -> Result<(), LtError> {
        self.op(id, OP_DHT_ANNOUNCE, 0, 0)
    }

    pub fn remove(&self, id: LtId, delete_files: bool) -> Result<(), LtError> {
        // SAFETY: live session.
        Self::check(unsafe { vg_lt_remove(self.raw, id.0, c_int::from(delete_files)) })
    }

    /// Set the flags in `mask` to their values in `flags`.
    pub fn set_flags(&self, id: LtId, flags: TFlags, mask: TFlags) -> Result<(), LtError> {
        // SAFETY: live session.
        Self::check(unsafe { vg_lt_set_tflags(self.raw, id.0, flags.bits(), mask.bits()) })
    }

    pub fn set_file_priorities(&self, id: LtId, priorities: &[u8]) -> Result<(), LtError> {
        // SAFETY: live session; the slice is valid for its length.
        Self::check(unsafe { vg_lt_file_priorities(self.raw, id.0, priorities.as_ptr(), priorities.len()) })
    }

    /// Deadlines on pieces `first..=last`, `step_ms` apart, earliest first.
    pub fn piece_deadlines(&self, id: LtId, first: u32, last: u32, step_ms: u32) -> Result<(), LtError> {
        let c = |v: u32| c_int::try_from(v).unwrap_or(c_int::MAX);
        // SAFETY: live session.
        Self::check(unsafe { vg_lt_piece_deadlines(self.raw, id.0, c(first), c(last), c(step_ms)) })
    }

    pub fn connect_peer(&self, id: LtId, peer: SocketAddr) -> Result<(), LtError> {
        let p = cstr(&peer.to_string());
        // SAFETY: live session; the string outlives the call.
        Self::check(unsafe { vg_lt_connect_peer(self.raw, id.0, p.as_ptr()) })
    }

    /// This torrent's own caps and limits; `None` is none. Live.
    pub fn set_torrent_limits(&self, id: LtId, download_bps: Option<u64>, upload_bps: Option<u64>) -> Result<(), LtError> {
        self.set_torrent_limits_full(id, download_bps, upload_bps, None, None)
    }

    pub fn set_torrent_limits_full(
        &self,
        id: LtId,
        download_bps: Option<u64>,
        upload_bps: Option<u64>,
        max_connections: Option<u32>,
        max_uploads: Option<u32>,
    ) -> Result<(), LtError> {
        let count = |v: Option<u32>| v.map(|v| c_int::try_from(v).unwrap_or(c_int::MAX)).unwrap_or(0);
        // SAFETY: live session.
        Self::check(unsafe {
            vg_lt_set_torrent_limits(self.raw, id.0, crate_rate(download_bps), crate_rate(upload_bps), count(max_connections), count(max_uploads))
        })
    }

    /// Rename file `file` to `new_name` (a path relative to the save path;
    /// the caller has checked it). `FileRenamed`/`FileRenameFailed` follows.
    pub fn rename_file(&self, id: LtId, file: usize, new_name: &str) -> Result<(), LtError> {
        let f = c_int::try_from(file).map_err(|_| LtError::Failed("no such file".into()))?;
        let n = cstr(new_name);
        // SAFETY: live session; string outlives the call.
        Self::check(unsafe { vg_lt_rename_file(self.raw, id.0, f, n.as_ptr()) })
    }

    /// Move the torrent's files to `to`, never replacing a file already there.
    /// `StorageMoved`/`StorageMoveFailed` follows.
    pub fn move_storage(&self, id: LtId, to: &Path) -> Result<(), LtError> {
        let p = cstr(&to.to_string_lossy());
        // SAFETY: live session; string outlives the call.
        Self::check(unsafe { vg_lt_move_storage(self.raw, id.0, p.as_ptr()) })
    }

    pub fn add_url_seed(&self, id: LtId, url: &str) -> Result<(), LtError> {
        let u = cstr(url);
        // SAFETY: live session.
        Self::check(unsafe { vg_lt_url_seed(self.raw, id.0, u.as_ptr(), 1) })
    }

    pub fn remove_url_seed(&self, id: LtId, url: &str) -> Result<(), LtError> {
        let u = cstr(url);
        // SAFETY: live session.
        Self::check(unsafe { vg_lt_url_seed(self.raw, id.0, u.as_ptr(), 0) })
    }

    /// The torrent's web seeds. Blocking.
    pub fn url_seeds(&self, id: LtId) -> Vec<String> {
        // SAFETY: live session.
        let p = unsafe { vg_lt_url_seeds(self.raw, id.0) };
        take_cstr(p).map(|s| s.lines().filter(|l| !l.is_empty()).map(str::to_string).collect()).unwrap_or_default()
    }

    fn bytes(&self, id: LtId, resume: bool) -> Option<Vec<u8>> {
        let mut len = 0usize;
        // SAFETY: live session.
        let p = unsafe { vg_lt_bytes(self.raw, id.0, c_int::from(resume), &mut len) };
        take_bytes(p, len)
    }

    /// The .torrent file, once the metadata is known.
    pub fn torrent_file(&self, id: LtId) -> Option<Vec<u8>> {
        self.bytes(id, false)
    }

    /// The latest resume data (refreshed by [`request_resume`](Self::request_resume)).
    pub fn resume_data(&self, id: LtId) -> Option<Vec<u8>> {
        self.bytes(id, true)
    }

    /// Both identities. Blocking.
    pub fn info_hashes(&self, id: LtId) -> Option<Identities> {
        let (mut v1, mut v2, mut h1, mut h2) = ([0u8; 20], [0u8; 32], 0, 0);
        // SAFETY: live session; outputs writable for their sizes.
        let rc = unsafe { vg_lt_info_hashes(self.raw, id.0, v1.as_mut_ptr(), v2.as_mut_ptr(), &mut h1, &mut h2) };
        (rc == 0).then(|| ((h1 != 0).then_some(v1), (h2 != 0).then_some(v2)))
    }

    /// The engine's file list (padding included). Empty without metadata.
    pub fn files(&self, id: LtId) -> Vec<LtFile> {
        let mut n = 0usize;
        // SAFETY: live session.
        let p = unsafe { vg_lt_files(self.raw, id.0, &mut n) };
        if p.is_null() {
            return Vec::new();
        }
        // SAFETY: `p` holds `n` entries, each with an allocated path; freed below, once.
        let files = unsafe { std::slice::from_raw_parts(p, n) }
            .iter()
            .map(|f| LtFile {
                // SAFETY: allocated NUL-terminated by the shim.
                path: unsafe { CStr::from_ptr(f.path) }.to_string_lossy().into_owned(),
                size: f.size.max(0) as u64,
                pad: f.pad != 0,
            })
            .collect();
        // SAFETY: allocated by the shim; freed exactly once.
        unsafe { vg_lt_free_files(p, n) };
        files
    }

    /// Per piece: bit 0 verified, bit 1 being downloaded; and how many peers
    /// have it. Blocking.
    pub fn pieces(&self, id: LtId) -> Option<(Vec<u8>, Vec<i32>)> {
        let mut cap = 4096usize;
        loop {
            let mut state = vec![0u8; cap];
            let mut avail = vec![0 as c_int; cap];
            // SAFETY: live session; buffers writable for `cap`.
            let n = unsafe { vg_lt_pieces(self.raw, id.0, state.as_mut_ptr(), avail.as_mut_ptr(), c_int::try_from(cap).unwrap_or(c_int::MAX)) };
            if n < 0 {
                return None;
            }
            let n = n as usize;
            if n > cap {
                cap = n;
                continue;
            }
            state.truncate(n);
            avail.truncate(n);
            return Some((state, avail));
        }
    }

    /// Where file `file` lies: (offset in the torrent, size, piece length,
    /// pieces). An error without metadata or for a file it does not have.
    pub fn file_span(&self, id: LtId, file: usize) -> Result<(u64, u64, u64, u32), LtError> {
        let file = c_int::try_from(file).map_err(|_| LtError::Failed("no such file".into()))?;
        let (mut offset, mut size, mut piece_len, mut pieces) = (0i64, 0i64, 0 as c_int, 0 as c_int);
        // SAFETY: live session; the four outputs are writable.
        match unsafe { vg_lt_file_span(self.raw, id.0, file, &mut offset, &mut size, &mut piece_len, &mut pieces) } {
            0 if piece_len > 0 => Ok((offset.max(0) as u64, size.max(0) as u64, piece_len as u64, pieces.max(0) as u32)),
            1 => Err(LtError::NoSuchTorrent),
            2 => Err(LtError::NoMetadata),
            _ => Err(LtError::Failed("no such file in the torrent".into())),
        }
    }

    /// Fetch the first `bytes` of file `file` before the rest of the torrent:
    /// the pieces they lie in get deadlines, earliest first. Integrity,
    /// accounting and the adapters are untouched: the pieces are verified as
    /// any other, and they come over the connections the torrent has.
    pub fn want_file_start(&self, id: LtId, file: usize, bytes: u64) -> Result<(), LtError> {
        let (offset, size, piece_len, _) = self.file_span(id, file)?;
        let len = bytes.min(size);
        if len == 0 {
            return Ok(());
        }
        let first = (offset / piece_len) as u32;
        let last = ((offset + len - 1) / piece_len) as u32;
        self.piece_deadlines(id, first, last, 100)
    }

    /// The first and last `bytes` of a file before the rest (an index at the end).
    pub fn want_file_ends(&self, id: LtId, file: usize, bytes: u64) -> Result<(), LtError> {
        let (offset, size, piece_len, _) = self.file_span(id, file)?;
        if size == 0 {
            return Ok(());
        }
        let len = bytes.min(size);
        let first = (offset / piece_len) as u32;
        let first_end = ((offset + len - 1) / piece_len) as u32;
        let tail_start = ((offset + size - len) / piece_len) as u32;
        let last = ((offset + size - 1) / piece_len) as u32;
        self.piece_deadlines(id, first, first_end, 100)?;
        self.piece_deadlines(id, tail_start, last, 100)
    }

    /// Piece `piece`, if the torrent has it (checked against its hash). Blocking.
    fn read_piece(&self, id: LtId, piece: u32, cap: usize) -> Result<Option<Vec<u8>>, LtError> {
        let piece = c_int::try_from(piece).map_err(|_| LtError::Failed("no such piece".into()))?;
        let mut buf = vec![0u8; cap];
        let mut err = RawErr::new();
        // SAFETY: live session; `buf` and `err` are writable for their lengths.
        let n = unsafe { vg_lt_read_piece(self.raw, id.0, piece, buf.as_mut_ptr(), buf.len(), READ_PIECE_WAIT_MS, &mut err) };
        match n {
            0 => Ok(None),
            n if n > 0 => {
                buf.truncate(n as usize);
                Ok(Some(buf))
            }
            -1 => Err(LtError::NoSuchTorrent),
            -5 => Err(LtError::Timeout),
            _ => Err(LtError::Failed(format!("a piece could not be read back: {}", from_buf(&err.message)))),
        }
    }

    /// Copy the start of file `file`, as far as it has arrived unbroken,
    /// into a new file `to`: at most `max` bytes. Returns how many. Blocking.
    ///
    /// Pieces arrive in any order, so the file on disk cannot say where its
    /// start ends, and a verified piece may still be in libtorrent's write
    /// queue. Each piece is read back through libtorrent instead, only if it
    /// has passed its hash check, and the copy stops at the first piece that
    /// has not.
    pub fn copy_file_start(&self, id: LtId, file: usize, to: &Path, max: u64) -> Result<u64, LtError> {
        use std::io::Write;
        let (offset, size, piece_len, pieces) = self.file_span(id, file)?;
        let limit = max.min(size);
        let unwritable = |e: std::io::Error| LtError::Failed(format!("the preview could not be written: {e}"));
        let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(to).map_err(unwritable)?;
        let mut copied = 0u64;
        let mut piece = offset / piece_len;
        let mut skip = (offset % piece_len) as usize;
        while copied < limit && piece < u64::from(pieces) {
            let Some(data) = self.read_piece(id, piece as u32, piece_len as usize)? else { break };
            let part = data.get(skip..).unwrap_or_default();
            let take = part.len().min(usize::try_from(limit - copied).unwrap_or(usize::MAX));
            out.write_all(&part[..take]).map_err(unwritable)?;
            copied += take as u64;
            skip = 0;
            piece += 1;
        }
        out.flush().map_err(unwritable)?;
        Ok(copied)
    }

    /// Close deterministically: the pump stops, the session aborts and every
    /// file is closed before this returns. Blocking. Save resume data first.
    pub fn close(mut self) {
        let raw = std::mem::replace(&mut self.raw, std::ptr::null_mut());
        if !raw.is_null() {
            // SAFETY: `raw` came from `vg_lt_session_new` and is freed exactly once.
            unsafe { vg_lt_session_free(raw) };
        }
    }
}

impl Drop for LtSession {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `raw` came from `vg_lt_session_new` and is freed exactly once.
            unsafe { vg_lt_session_free(self.raw) };
        }
    }
}

fn event_of(e: &RawEvent) -> LtEvent {
    let id = LtId(e.id);
    let text = from_buf(&e.text);
    match e.kind {
        1 => LtEvent::Metadata(id),
        2 => LtEvent::Finished(id),
        3 => LtEvent::Flushed(id),
        4 => LtEvent::Error { id, code: e.a, file: e.b != 0, message: text },
        5 => LtEvent::StorageMoved { id, path: text },
        6 => LtEvent::StorageMoveFailed { id, code: e.a, message: text },
        7 => LtEvent::FileRenamed { id, file: e.a.max(0) as usize, name: text },
        8 => LtEvent::FileRenameFailed { id, file: e.a.max(0) as usize, message: text },
        9 => LtEvent::ResumeSaved { id, generation: e.a },
        10 => LtEvent::ResumeFailed { id, message: text },
        11 => LtEvent::HashFailed { id, piece: e.a.max(0) as u32 },
        12 => LtEvent::PeerBanned { id, peer: text },
        13 => LtEvent::AlertsDropped(e.a.max(0) as u64),
        14 => LtEvent::TrackerError { id, url: text, times_in_row: e.a },
        15 => LtEvent::TrackerReply { id, url: text, peers: e.a },
        16 => LtEvent::PortMapped { transport: e.a, external_port: e.b },
        17 => LtEvent::PortMapError { transport: e.a, message: text },
        18 => LtEvent::Checked(id),
        19 => LtEvent::ListenFailed { port: e.a, message: text },
        20 => LtEvent::WebSeedError { id, url: text, message: e.a },
        21 => LtEvent::FilePriorities { id, error: e.a },
        22 => LtEvent::ScrapeReply { id, url: text, complete: e.a, incomplete: e.b },
        23 => LtEvent::ScrapeFailed { id, url: text },
        24 => LtEvent::PeerBlocked { id, reason: e.a },
        25 => LtEvent::EventsDropped(e.a.max(0) as u64),
        other => LtEvent::Other(other),
    }
}

/// A .torrent file from resume data (which carries the info dict, trackers
/// and web seeds).
pub fn torrent_from_resume(resume: &[u8]) -> Result<Vec<u8>, LtError> {
    let (mut len, mut err) = (0usize, RawErr::new());
    // SAFETY: slice valid for its length; outputs writable.
    let p = unsafe { vg_lt_torrent_from_resume(resume.as_ptr(), resume.len(), &mut len, &mut err) };
    take_bytes(p, len).ok_or_else(|| err.into_error(LtError::Failed))
}

/// What to put in a new torrent.
#[derive(Debug, Clone, Default)]
pub struct CreateSpec {
    /// The file or folder to share.
    pub root: std::path::PathBuf,
    /// 0: libtorrent chooses.
    pub piece_size: u32,
    pub v1_only: bool,
    pub v2_only: bool,
    pub private: bool,
    /// (url, tier)
    pub trackers: Vec<(String, u8)>,
    pub web_seeds: Vec<String>,
    pub comment: Option<String>,
    pub creator: Option<String>,
}

/// Progress of a [`create_torrent`] call, readable from another thread.
#[derive(Debug, Default)]
pub struct CreateProgress {
    pub hashed: std::sync::atomic::AtomicI64,
    pub total: std::sync::atomic::AtomicI64,
    pub cancel: std::sync::atomic::AtomicI32,
}

/// Hash the files and build a .torrent. Blocking; `progress.cancel` stops it.
pub fn create_torrent(spec: &CreateSpec, progress: &CreateProgress) -> Result<Vec<u8>, LtError> {
    let root = cstr(&spec.root.to_string_lossy());
    let trackers: Vec<CString> = spec.trackers.iter().map(|(u, _)| cstr(u)).collect();
    let tracker_ptrs: Vec<*const c_char> = trackers.iter().map(|t| t.as_ptr()).collect();
    let tiers: Vec<c_int> = spec.trackers.iter().map(|(_, t)| c_int::from(*t)).collect();
    let seeds: Vec<CString> = spec.web_seeds.iter().map(|u| cstr(u)).collect();
    let seed_ptrs: Vec<*const c_char> = seeds.iter().map(|t| t.as_ptr()).collect();
    let comment = spec.comment.as_deref().map(cstr);
    let creator = spec.creator.as_deref().map(cstr);
    let raw = RawCreate {
        root: root.as_ptr(),
        piece_size: c_int::try_from(spec.piece_size).unwrap_or(0),
        v1_only: c_int::from(spec.v1_only),
        v2_only: c_int::from(spec.v2_only),
        private_flag: c_int::from(spec.private),
        trackers: tracker_ptrs.as_ptr(),
        tracker_tiers: tiers.as_ptr(),
        ntrackers: tracker_ptrs.len(),
        url_seeds: seed_ptrs.as_ptr(),
        nseeds: seed_ptrs.len(),
        comment: comment.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
        creator: creator.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
        progress_pieces: progress.hashed.as_ptr(),
        total_pieces: progress.total.as_ptr(),
        cancel: progress.cancel.as_ptr(),
    };
    let (mut len, mut err) = (0usize, RawErr::new());
    // SAFETY: every pointer outlives the call; the atomics are only written by
    // the shim through these pointers as plain integers, and read here atomically.
    let p = unsafe { vg_lt_create(&raw, &mut len, &mut err) };
    take_bytes(p, len).ok_or_else(|| err.into_error(LtError::Failed))
}

/// What libtorrent reads in a .torrent, without a session: its identities,
/// how many files it has and their total size (padding left out).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTorrent {
    pub identities: Identities,
    pub files: u64,
    pub total_bytes: u64,
}

/// Read a .torrent the way an add would. Used to cross-check VoltGet's own reader.
pub fn parse_torrent(bytes: &[u8]) -> Result<ParsedTorrent, LtError> {
    let (mut v1, mut v2, mut h1, mut h2, mut files, mut total) = ([0u8; 20], [0u8; 32], 0, 0, 0i64, 0i64);
    let mut err = RawErr::new();
    // SAFETY: `bytes` outlives the call; outputs are writable for their sizes.
    let rc = unsafe { vg_lt_parse_torrent(bytes.as_ptr(), bytes.len(), v1.as_mut_ptr(), v2.as_mut_ptr(), &mut h1, &mut h2, &mut files, &mut total, &mut err) };
    if rc != 0 {
        return Err(err.into_error(LtError::Failed));
    }
    Ok(ParsedTorrent { identities: ((h1 != 0).then_some(v1), (h2 != 0).then_some(v2)), files: files.max(0) as u64, total_bytes: total.max(0) as u64 })
}

#[cfg(feature = "test-hooks")]
extern "C" {
    fn vg_lt_test_session_starts(started: *mut c_int, early: *mut c_int);
}

/// Test builds only: the sessions started in this process, and how many of
/// them started before the shim had loaded Windows' adapter-list API (S15: a
/// session listing adapters while another loads it can be left without an
/// IPv6 listen socket).
#[cfg(feature = "test-hooks")]
pub fn session_starts() -> (i32, i32) {
    let (mut started, mut early) = (0, 0);
    // SAFETY: both outputs are writable ints.
    unsafe { vg_lt_test_session_starts(&mut started, &mut early) };
    (started, early)
}

#[cfg(feature = "test-hooks")]
extern "C" {
    fn vg_lt_attribution_selftest(why: *mut c_char, cap: usize) -> c_int;
}

/// Test builds only: the shim's per-adapter attribution rules, driven with
/// made-up peer lists (no session). `Err` names the rule broken and why.
#[cfg(feature = "test-hooks")]
pub fn attribution_selftest() -> Result<(), String> {
    let mut why = [0 as c_char; 256];
    // SAFETY: `why` is writable for its length; the shim writes a NUL-ended string.
    let rule = unsafe { vg_lt_attribution_selftest(why.as_mut_ptr(), why.len()) };
    if rule == 0 {
        return Ok(());
    }
    // SAFETY: NUL-ended by the shim.
    let text = unsafe { std::ffi::CStr::from_ptr(why.as_ptr()) }.to_string_lossy().into_owned();
    Err(format!("rule {rule}: {text}"))
}
