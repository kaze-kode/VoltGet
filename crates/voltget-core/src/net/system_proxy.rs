// SPDX-License-Identifier: AGPL-3.0-only
//! The proxy Windows is set to use: the user's Internet settings, a proxy
//! auto-config (PAC) script, or proxy auto-discovery (WPAD) — all evaluated
//! by WinHTTP, the same engine Windows services use, so VoltGet needs no
//! JavaScript engine of its own for PAC.
//!
//! What a failure means is deliberate:
//!
//! * **Auto-detection finding nothing** (no WPAD on the network — the usual
//!   case on a home network with "Automatically detect settings" on) means
//!   "no proxy", exactly as it does for Windows and every browser.
//! * **A PAC script that is configured but cannot be fetched or run** is an
//!   error: the user's settings say a proxy decides, and VoltGet does not
//!   quietly go direct instead.
//!
//! # Linux
//!
//! There is no one engine to ask, so the settings are read, in this order,
//! and the first source that sets a proxy decides:
//!
//! 1. **The environment**: `https_proxy`, `http_proxy`, `all_proxy` and
//!    `no_proxy`, in either case, the lowercase one winning.
//! 2. **GNOME**: `/usr/bin/gsettings list-recursively org.gnome.system.proxy`,
//!    run without a shell, with a cleared environment (only
//!    `XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS` and `HOME` put back) and
//!    at most 2 seconds. Mode `none` counts as "nothing set here".
//! 3. **KDE**: `[Proxy Settings]` in `kioslaverc` (`$XDG_CONFIG_HOME`, else
//!    `~/.config`). `ProxyType` 1 is manual; 4 (the environment) was read in
//!    step 1.
//!
//! An automatic configuration (GNOME mode `auto`, KDE `ProxyType` 2 or 3: a
//! PAC script or WPAD) is reported as not supported, an error like the
//! Windows PAC failure above: no script is ever fetched or run, and nothing
//! goes direct instead. So is a SOCKS5 or `https://` proxy, which
//! [`SystemProxy`] cannot carry. An account in a proxy address
//! (`http://user:password@host`) is dropped as it is read: never kept,
//! shown or logged.
//!
//! `no_proxy`, GNOME's `ignore-hosts` and KDE's `NoProxyFor` take the same
//! forms: a name (`example.com`, `.example.com` and `*.example.com` all mean
//! it and every subdomain), `*` (everything), an address, a range in CIDR
//! form, each optionally with `:port` (`[v6]:port` for IPv6). An entry with a
//! port is matched against the address being looked up; the bypass list
//! handed on (host only) leaves it out.

/// The longest `gsettings` may take before the GNOME settings are taken as
/// not there.
#[cfg(target_os = "linux")]
pub const GSETTINGS_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// What Windows is set to, as the user's Internet settings say. On Linux
/// the same structure carries what the environment, GNOME or KDE say (see
/// the module docs); [`SystemProxySettings`] is its neutral name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowsProxySettings {
    pub auto_detect: bool,
    pub auto_config_url: Option<String>,
    /// `host:port`, or `http=host:port;https=…;socks=…` per scheme.
    pub proxy: Option<String>,
    /// `;`-separated bypass entries, `<local>` included.
    pub bypass: Option<String>,
    /// Linux: why some of the settings cannot be followed as they are (an
    /// automatic configuration, a SOCKS5 or `https://` proxy, a list of the
    /// only hosts that use the proxy). Never set on Windows. Holds no
    /// account or password.
    pub unsupported: Option<String>,
}

/// The neutral name for the settings the system is set to.
pub type SystemProxySettings = WindowsProxySettings;

/// The proxy to use for one URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemProxy {
    Direct,
    /// `socks` is true when Windows names a SOCKS proxy (which WinINet means
    /// as SOCKS4).
    Proxy { host: String, port: u16, socks: bool },
}

/// Pick the entry for `scheme` out of a WinINet proxy list: `host:port`,
/// or `http=h:p;https=h:p;socks=h:p` (and PAC's `h:p;h2:p` lists, of which
/// the first is used).
pub fn pick(list: &str, scheme: &str) -> Option<SystemProxy> {
    let entries: Vec<&str> = list.split([';', ' ']).map(str::trim).filter(|e| !e.is_empty()).collect();
    let mut chosen: Option<(&str, bool)> = None;
    for e in &entries {
        match e.split_once('=') {
            Some((k, v)) if k.eq_ignore_ascii_case(scheme) => {
                chosen = Some((v, false));
                break;
            }
            Some((k, v)) if k.eq_ignore_ascii_case("socks") && chosen.is_none() => chosen = Some((v, true)),
            Some(_) => {}
            None if chosen.is_none() => chosen = Some((e, false)),
            None => {}
        }
    }
    let (hostport, socks) = chosen?;
    let hostport = hostport.trim_start_matches("http://").trim_start_matches("https://").trim_end_matches('/');
    if hostport.eq_ignore_ascii_case("direct") {
        return Some(SystemProxy::Direct);
    }
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => (h.trim_matches(['[', ']']), p.parse().ok()?),
        _ => (hostport, if socks { 1080 } else { 80 }),
    };
    (!host.is_empty()).then(|| SystemProxy::Proxy { host: host.to_ascii_lowercase(), port, socks })
}

/// Every entry of a proxy list for `scheme`, in order (ENG-053): a PAC
/// script's `h:p;h2:p;DIRECT` list whole, for failover. A WinINet list
/// tagged by scheme (`http=…;https=…`) names one proxy per scheme: that one.
pub fn pick_all(list: &str, scheme: &str) -> Vec<SystemProxy> {
    if list.contains('=') {
        return pick(list, scheme).into_iter().collect();
    }
    let mut out: Vec<SystemProxy> = Vec::new();
    for part in list.split(';') {
        let words: Vec<&str> = part.split_whitespace().collect();
        // PAC's own words, as WinHTTP may pass them on: `PROXY h:p`,
        // `SOCKS h:p`, `DIRECT`; or bare `h:p` entries, space-separated.
        let entries: Vec<(String, bool)> = match words.as_slice() {
            [] => Vec::new(),
            [kw, hp] if ["proxy", "http", "https"].contains(&kw.to_ascii_lowercase().as_str()) => vec![(hp.to_string(), false)],
            [kw, hp] if kw.to_ascii_lowercase().starts_with("socks") => vec![(hp.to_string(), true)],
            many => many.iter().map(|w| (w.to_string(), false)).collect(),
        };
        for (entry, socks) in entries {
            let picked = if socks { pick(&format!("socks={entry}"), scheme) } else { pick(&entry, scheme) };
            if let Some(p) = picked {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
            // Nothing after DIRECT is ever reached.
            if out.last() == Some(&SystemProxy::Direct) {
                return out;
            }
        }
    }
    out
}

/// Split Windows' bypass list into VoltGet's rules.
pub fn bypass_rules(list: &str) -> Vec<String> {
    list.split([';', ',', ' ']).map(str::trim).filter(|e| !e.is_empty()).map(str::to_string).collect()
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::Foundation::{GetLastError, GlobalFree};
    use windows_sys::Win32::Networking::WinHttp::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Read and free a WinHTTP-allocated string.
    unsafe fn take(p: windows_sys::core::PWSTR) -> Option<String> {
        if p.is_null() {
            return None;
        }
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
        GlobalFree(p as _);
        (!s.trim().is_empty()).then_some(s)
    }

    pub fn settings() -> WindowsProxySettings {
        // SAFETY: an out-parameter struct whose strings WinHTTP allocates and
        // `take` frees.
        unsafe {
            let mut c: WINHTTP_CURRENT_USER_IE_PROXY_CONFIG = std::mem::zeroed();
            if WinHttpGetIEProxyConfigForCurrentUser(&mut c) == 0 {
                return WindowsProxySettings::default();
            }
            WindowsProxySettings {
                auto_detect: c.fAutoDetect != 0,
                auto_config_url: take(c.lpszAutoConfigUrl),
                proxy: take(c.lpszProxy),
                bypass: take(c.lpszProxyBypass),
                unsupported: None,
            }
        }
    }

    pub fn for_url(url: &str) -> Result<(Vec<SystemProxy>, Vec<String>), String> {
        let s = settings();
        let scheme = url.split_once("://").map(|(s, _)| s.to_ascii_lowercase()).unwrap_or_else(|| "https".into());
        if s.auto_detect || s.auto_config_url.is_some() {
            // SAFETY: a session handle closed below, a NUL-terminated URL and
            // config URL that outlive the call, and strings freed by `take`.
            unsafe {
                let agent = wide("VoltGet");
                let session = WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_NO_PROXY, std::ptr::null(), std::ptr::null(), 0);
                if session.is_null() {
                    return Err("Windows could not start its proxy resolver".into());
                }
                let config_url = s.auto_config_url.as_deref().map(wide);
                let mut opts: WINHTTP_AUTOPROXY_OPTIONS = std::mem::zeroed();
                if let Some(cfg) = &config_url {
                    opts.dwFlags = WINHTTP_AUTOPROXY_CONFIG_URL;
                    opts.lpszAutoConfigUrl = cfg.as_ptr();
                } else {
                    opts.dwFlags = WINHTTP_AUTOPROXY_AUTO_DETECT;
                    opts.dwAutoDetectFlags = WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A;
                }
                opts.fAutoLogonIfChallenged = 1;
                let target = wide(url);
                let mut info: WINHTTP_PROXY_INFO = std::mem::zeroed();
                let ok = WinHttpGetProxyForUrl(session, target.as_ptr(), &mut opts, &mut info) != 0;
                let err = GetLastError();
                WinHttpCloseHandle(session);
                if ok {
                    let proxy = take(info.lpszProxy);
                    let bypass = take(info.lpszProxyBypass).map(|b| bypass_rules(&b)).unwrap_or_default();
                    return Ok(match (info.dwAccessType, proxy) {
                        (WINHTTP_ACCESS_TYPE_NAMED_PROXY, Some(p)) => (pick_all(&p, &scheme), bypass),
                        _ => (Vec::new(), bypass),
                    });
                }
                if config_url.is_some() {
                    return Err(format!("the proxy script Windows is set to use could not be used (WinHTTP error {err})"));
                }
                // Auto-detection found nothing (ERROR_WINHTTP_AUTODETECTION_FAILED
                // or any other auto-detect failure): no proxy, as for Windows
                // itself. A static proxy, if one is also set, still applies.
            }
        }
        let bypass = s.bypass.as_deref().map(bypass_rules).unwrap_or_default();
        Ok((s.proxy.as_deref().map(|p| pick_all(p, &scheme)).unwrap_or_default(), bypass))
    }
}

/// The system's proxy settings, read now: Windows' Internet settings, or on
/// Linux the environment, GNOME's or KDE's (the module docs). Empty
/// elsewhere. Blocking on Linux (`gsettings` may run): call off the async
/// threads.
pub fn system_settings() -> WindowsProxySettings {
    #[cfg(windows)]
    {
        imp::settings()
    }
    #[cfg(target_os = "linux")]
    {
        desktop::settings(&linux::read())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        WindowsProxySettings::default()
    }
}

/// The old name of [`system_settings`], kept for its callers.
pub fn windows_settings() -> WindowsProxySettings {
    system_settings()
}

/// The proxies the system would use for `url`, in the order to try them
/// (empty, or `[Direct]`, for none), with its bypass list. Blocking: on
/// Windows a PAC script may be downloaded and run, on Linux `gsettings` may
/// run. Call off the async threads.
pub fn system_proxy_for(url: &str) -> Result<(Vec<SystemProxy>, Vec<String>), String> {
    #[cfg(windows)]
    {
        imp::for_url(url)
    }
    #[cfg(target_os = "linux")]
    {
        desktop::route(&linux::current(), url)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = url;
        Ok((Vec::new(), Vec::new()))
    }
}

/// The old name of [`system_proxy_for`], kept for its callers.
pub fn windows_proxy_for(url: &str) -> Result<(Vec<SystemProxy>, Vec<String>), String> {
    system_proxy_for(url)
}

/// The Linux settings as data: what each source says, and what that means
/// for one address or for the import form. Pure, so it is tested on every
/// system; read from the machine only by [`linux`].
#[cfg(any(target_os = "linux", test))]
mod desktop {
    use std::collections::HashMap;
    use std::net::IpAddr;

    use super::{SystemProxy, WindowsProxySettings};

    /// How the proxy itself is spoken to.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Scheme {
        Http,
        /// An HTTP proxy reached over TLS (`https://`).
        Https,
        Socks4,
        Socks5,
    }

    /// One proxy. Never an account: that is dropped as it is read.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct Endpoint {
        pub scheme: Scheme,
        pub host: String,
        pub port: u16,
    }

    /// One "connect directly" entry: a rule as `net::proxy` matches hosts,
    /// and the only port it covers, when it names one.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct Exception {
        pub rule: String,
        pub port: Option<u16>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct Manual {
        pub http: Option<Endpoint>,
        pub https: Option<Endpoint>,
        /// For a scheme with none of its own: `all_proxy`, or the desktop's
        /// SOCKS proxy.
        pub fallback: Option<Endpoint>,
        pub exceptions: Vec<Exception>,
        /// KDE's `ReversedException`: the list names the only hosts that use
        /// the proxy.
        pub reversed: bool,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum Found {
        /// No source sets a proxy: connect directly.
        Nothing,
        Manual(Manual),
        /// A PAC script (its address) or WPAD (`None`). Never fetched or run.
        Automatic(Option<String>),
        /// A source sets a proxy that cannot be read. Its value is never
        /// repeated: it may hold a password.
        Unreadable(&'static str),
    }

    pub(super) const AUTOMATIC: &str = "the system is set to find its proxy automatically (a proxy script or auto-discovery), which VoltGet does not do on Linux; choose the proxy in VoltGet's own settings";
    const REVERSED: &str = "the system's proxy is set for the listed sites only, which cannot be imported; choose the proxy in VoltGet's own settings";

    /// The environment's settings. Nothing set: [`Found::Nothing`].
    pub(super) fn from_env(env: &HashMap<String, String>) -> Found {
        let mut slots: [Option<Endpoint>; 3] = [None, None, None];
        for (i, name) in ["http_proxy", "https_proxy", "all_proxy"].into_iter().enumerate() {
            if let Some(value) = env_var(env, name) {
                match endpoint(value, Scheme::Http) {
                    Some(e) => slots[i] = Some(e),
                    None => return Found::Unreadable(name),
                }
            }
        }
        if slots.iter().all(Option::is_none) {
            return Found::Nothing;
        }
        let [http, https, fallback] = slots;
        let exceptions = env_var(env, "no_proxy").map(exception_list).unwrap_or_default();
        Found::Manual(Manual { http, https, fallback, exceptions, reversed: false })
    }

    /// `name`, else `NAME`: the lowercase one wins. Empty is not set.
    fn env_var<'a>(env: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
        fn one<'b>(env: &'b HashMap<String, String>, key: &str) -> Option<&'b str> {
            env.get(key).map(|v| v.trim()).filter(|v| !v.is_empty())
        }
        one(env, name).or_else(|| one(env, &name.to_ascii_uppercase()))
    }

    /// What `gsettings list-recursively org.gnome.system.proxy` printed.
    pub(super) fn from_gnome(listing: &str) -> Found {
        let mut values: HashMap<String, String> = HashMap::new();
        for line in listing.lines() {
            let mut parts = line.trim().splitn(3, ' ');
            let (Some(schema), Some(key), Some(value)) = (parts.next(), parts.next(), parts.next()) else { continue };
            values.insert(format!("{schema} {key}"), value.trim().to_string());
        }
        let get = |key: &str| values.get(&format!("org.gnome.system.proxy{key}")).map(String::as_str);
        match get(" mode").and_then(gvariant_string).as_deref() {
            Some("manual") => {}
            Some("auto") => {
                let script = get(" autoconfig-url").and_then(gvariant_string).filter(|u| !u.trim().is_empty());
                return Found::Automatic(script);
            }
            // `none`, or no answer: nothing set here.
            _ => return Found::Nothing,
        }
        let endpoint_of = |schema: &str, scheme: Scheme| -> Result<Option<Endpoint>, ()> {
            let host = get(&format!(".{schema} host")).and_then(gvariant_string).unwrap_or_default();
            let port = get(&format!(".{schema} port")).and_then(gvariant_int).unwrap_or(0);
            // A scheme typed into the host field is not part of the name.
            let host = host.split_once("://").map_or(host.as_str(), |(_, h)| h).trim().trim_end_matches('/');
            let host = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
            if host.is_empty() || port <= 0 {
                return Ok(None);
            }
            let port = u16::try_from(port).map_err(|_| ())?;
            if !valid_host(&host) {
                return Err(());
            }
            Ok(Some(Endpoint { scheme, host, port }))
        };
        // GNOME's HTTPS proxy is an HTTP proxy used for https addresses, and
        // when it is empty the HTTP one serves them; its SOCKS proxy serves
        // everything else.
        let (Ok(http), Ok(https), Ok(socks)) =
            (endpoint_of("http", Scheme::Http), endpoint_of("https", Scheme::Http), endpoint_of("socks", Scheme::Socks5))
        else {
            return Found::Unreadable("the GNOME settings");
        };
        let ignore = get(" ignore-hosts").map(gvariant_strings).unwrap_or_default();
        Found::Manual(Manual {
            https: https.or_else(|| http.clone()),
            http,
            fallback: socks,
            exceptions: ignore.iter().filter_map(|h| exception(h)).collect(),
            reversed: false,
        })
    }

    /// The contents of `kioslaverc`.
    pub(super) fn from_kde(text: &str) -> Found {
        let mut in_section = false;
        let mut values: HashMap<String, String> = HashMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                in_section = line == "[Proxy Settings]";
                continue;
            }
            if !in_section || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else { continue };
            // `httpProxy[$e]`: the marker is not part of the name.
            let key = key.split('[').next().unwrap_or(key).trim();
            values.insert(key.to_string(), value.trim().to_string());
        }
        let get = |key: &str| values.get(key).map(String::as_str).filter(|v| !v.is_empty());
        match get("ProxyType").and_then(|t| t.parse::<u8>().ok()) {
            Some(1) => {}
            Some(2) => return Found::Automatic(get("Proxy Config Script").map(str::to_string)),
            Some(3) => return Found::Automatic(None),
            // 0: none. 4: the environment, which was read first.
            _ => return Found::Nothing,
        }
        let endpoint_of = |key: &str, default: Scheme| -> Result<Option<Endpoint>, ()> {
            let Some(value) = get(key) else { return Ok(None) };
            // `http://host 8080` (KDE's own form) or `http://host:8080`.
            let mut words = value.split_whitespace();
            let first = words.next().unwrap_or("");
            let joined = match words.next() {
                Some(port) => format!("{}:{port}", first.trim_end_matches('/')),
                None => first.to_string(),
            };
            let host_part = joined.split_once("://").map_or(joined.as_str(), |(_, h)| h);
            if host_part.trim_matches('/').is_empty() {
                return Ok(None);
            }
            endpoint(&joined, default).map(Some).ok_or(())
        };
        let (Ok(http), Ok(https), Ok(socks)) =
            (endpoint_of("httpProxy", Scheme::Http), endpoint_of("httpsProxy", Scheme::Http), endpoint_of("socksProxy", Scheme::Socks5))
        else {
            return Found::Unreadable("the KDE settings");
        };
        let reversed = get("ReversedException").is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
        Found::Manual(Manual {
            https: https.or_else(|| http.clone()),
            http,
            fallback: socks,
            exceptions: get("NoProxyFor").map(exception_list).unwrap_or_default(),
            reversed,
        })
    }

    /// The sources in order: the environment, then GNOME, then KDE. A later
    /// one is asked only when the ones before it set nothing.
    pub(super) fn resolve(
        env: &HashMap<String, String>,
        gnome: impl FnOnce() -> Option<String>,
        kde: impl FnOnce() -> Option<String>,
    ) -> Found {
        let found = from_env(env);
        if found != Found::Nothing {
            return found;
        }
        if let Some(listing) = gnome() {
            let found = from_gnome(&listing);
            if found != Found::Nothing {
                return found;
            }
        }
        kde().map(|text| from_kde(&text)).unwrap_or(Found::Nothing)
    }

    /// The proxies for `url` and the bypass list, as
    /// [`super::system_proxy_for`] gives them.
    pub(super) fn route(found: &Found, url: &str) -> Result<(Vec<SystemProxy>, Vec<String>), String> {
        let m = match found {
            Found::Nothing => return Ok((Vec::new(), Vec::new())),
            Found::Automatic(_) => return Err(AUTOMATIC.into()),
            Found::Unreadable(source) => return Err(format!("the proxy set in {source} could not be read")),
            Found::Manual(m) => m,
        };
        let bypass = bypass_list(m);
        let Some((scheme, host, port)) = target(url) else {
            return Err("the address could not be read to choose its proxy".into());
        };
        // Listed and not reversed, or reversed and not listed: direct.
        if excepted(&m.exceptions, &host, port) != m.reversed {
            return Ok((Vec::new(), bypass));
        }
        let own = match scheme.as_str() {
            "https" => m.https.as_ref(),
            "http" => m.http.as_ref(),
            _ => None,
        };
        match own.or(m.fallback.as_ref()) {
            None => Ok((Vec::new(), bypass)),
            Some(e) => Ok((vec![as_system(e)?], bypass)),
        }
    }

    /// The settings as the import form reads them.
    pub(super) fn settings(found: &Found) -> WindowsProxySettings {
        let m = match found {
            Found::Nothing => return WindowsProxySettings::default(),
            Found::Automatic(script) => {
                return WindowsProxySettings {
                    auto_detect: script.is_none(),
                    auto_config_url: script.clone(),
                    unsupported: Some(AUTOMATIC.into()),
                    ..Default::default()
                }
            }
            Found::Unreadable(source) => {
                return WindowsProxySettings { unsupported: Some(format!("the proxy set in {source} could not be read")), ..Default::default() }
            }
            Found::Manual(m) => m,
        };
        if m.reversed {
            return WindowsProxySettings { unsupported: Some(REVERSED.into()), ..Default::default() };
        }
        let mut entries: Vec<String> = Vec::new();
        let mut not_followed = false;
        for (key, e) in [("http=", &m.http), ("https=", &m.https), ("", &m.fallback)] {
            let Some(e) = e else { continue };
            let at = if e.host.contains(':') { format!("[{}]:{}", e.host, e.port) } else { format!("{}:{}", e.host, e.port) };
            match e.scheme {
                Scheme::Http => entries.push(format!("{key}{at}")),
                Scheme::Socks4 => entries.push(format!("socks={at}")),
                Scheme::Https | Scheme::Socks5 => not_followed = true,
            }
        }
        let bypass = bypass_list(m);
        WindowsProxySettings {
            proxy: (!entries.is_empty()).then(|| entries.join(";")),
            bypass: (!bypass.is_empty()).then(|| bypass.join(";")),
            unsupported: not_followed.then(|| "the system's SOCKS5 or https:// proxy cannot be followed from the system settings; set it in VoltGet's own settings".to_string()),
            ..Default::default()
        }
    }

    /// `scheme://user:password@host:port/`, the scheme and the port
    /// optional. The account is dropped here.
    pub(super) fn endpoint(value: &str, default: Scheme) -> Option<Endpoint> {
        let value = value.trim();
        let (scheme, rest) = match value.split_once("://") {
            Some((s, rest)) => {
                let scheme = match s.to_ascii_lowercase().as_str() {
                    "http" => Scheme::Http,
                    "https" => Scheme::Https,
                    "socks4" | "socks4a" => Scheme::Socks4,
                    "socks" | "socks5" | "socks5h" => Scheme::Socks5,
                    _ => return None,
                };
                (scheme, rest)
            }
            None => (default, value),
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let at = authority.rsplit('@').next().unwrap_or(authority);
        let (host, port) = host_port(at)?;
        let port = port.unwrap_or(match scheme {
            Scheme::Http => 80,
            Scheme::Https => 443,
            Scheme::Socks4 | Scheme::Socks5 => 1080,
        });
        (port != 0 && valid_host(&host)).then_some(Endpoint { scheme, host, port })
    }

    /// `host`, `host:port`, `[v6]` or `[v6]:port`, lower case, no brackets.
    fn host_port(s: &str) -> Option<(String, Option<u16>)> {
        let s = s.trim();
        if let Some(rest) = s.strip_prefix('[') {
            let (addr, after) = rest.split_once(']')?;
            let port = match after {
                "" => None,
                p => Some(p.strip_prefix(':')?.parse().ok()?),
            };
            return Some((addr.to_ascii_lowercase(), port));
        }
        match s.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => Some((h.to_ascii_lowercase(), Some(p.parse().ok()?))),
            // More than one colon: a bare IPv6 address, or nothing.
            Some(_) => s.parse::<std::net::Ipv6Addr>().ok().map(|_| (s.to_ascii_lowercase(), None)),
            None => Some((s.to_ascii_lowercase(), None)),
        }
    }

    fn valid_host(h: &str) -> bool {
        !h.is_empty() && !h.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '@' | '[' | ']' | '\\'))
    }

    /// A `no_proxy` or `NoProxyFor` list: commas or spaces between entries.
    pub(super) fn exception_list(list: &str) -> Vec<Exception> {
        list.split(|c: char| c == ',' || c.is_whitespace()).filter_map(exception).collect()
    }

    /// One entry; see the module docs for the forms. Unreadable: `None`.
    pub(super) fn exception(entry: &str) -> Option<Exception> {
        let e = entry.trim().to_ascii_lowercase();
        if e.is_empty() {
            return None;
        }
        if e == "*" {
            return Some(Exception { rule: "*".into(), port: None });
        }
        if let Some((net, bits)) = e.split_once('/') {
            let net = net.trim_start_matches('[').trim_end_matches(']');
            let fits = match (net.parse::<IpAddr>(), bits.parse::<u8>()) {
                (Ok(IpAddr::V4(_)), Ok(b)) => b <= 32,
                (Ok(IpAddr::V6(_)), Ok(b)) => b <= 128,
                _ => false,
            };
            return fits.then(|| Exception { rule: format!("{net}/{bits}"), port: None });
        }
        let (host, port) = host_port(&e)?;
        if host.parse::<IpAddr>().is_ok() {
            return Some(Exception { rule: host, port });
        }
        let name = host.strip_prefix("*.").or_else(|| host.strip_prefix('.')).unwrap_or(host.as_str());
        if !valid_host(name) {
            return None;
        }
        // Any other `*` is a pattern, read as VoltGet's own rules read one.
        let rule = if name.contains('*') { host.clone() } else { format!(".{name}") };
        Some(Exception { rule, port })
    }

    /// Whether `host` (lower case, no brackets) on `port` is on the list.
    fn excepted(list: &[Exception], host: &str, port: u16) -> bool {
        list.iter().any(|x| x.port.is_none_or(|p| p == port) && crate::net::proxy::bypass_matches(&x.rule, host))
    }

    /// The host-only rules, for the engine's own bypass list. An entry with
    /// a port is matched by [`route`] and left out here; a reversed list
    /// gives none.
    fn bypass_list(m: &Manual) -> Vec<String> {
        if m.reversed {
            return Vec::new();
        }
        m.exceptions.iter().filter(|x| x.port.is_none()).map(|x| x.rule.clone()).collect()
    }

    /// The scheme, host and port of a URL.
    fn target(url: &str) -> Option<(String, String, u16)> {
        let (scheme, rest) = url.trim().split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let at = authority.rsplit('@').next().unwrap_or(authority);
        let (host, port) = host_port(at)?;
        let port = port.or(match scheme.as_str() {
            "http" => Some(80),
            "https" => Some(443),
            "ftp" => Some(21),
            _ => None,
        })?;
        Some((scheme, host, port))
    }

    /// The proxy as [`SystemProxy`] carries it. SOCKS5 and a TLS proxy it
    /// cannot carry: an error, never a connection around the proxy.
    fn as_system(e: &Endpoint) -> Result<SystemProxy, String> {
        match e.scheme {
            Scheme::Http => Ok(SystemProxy::Proxy { host: e.host.clone(), port: e.port, socks: false }),
            Scheme::Socks4 => Ok(SystemProxy::Proxy { host: e.host.clone(), port: e.port, socks: true }),
            Scheme::Socks5 => Err("the system proxy is a SOCKS5 proxy, which VoltGet follows only when it is set in VoltGet's own proxy settings".into()),
            Scheme::Https => Err("the system proxy is reached over HTTPS, which VoltGet follows only when it is set in VoltGet's own proxy settings".into()),
        }
    }

    /// One GVariant text value that is a string: `'…'` or `"…"`.
    fn gvariant_string(v: &str) -> Option<String> {
        let (s, rest) = quoted(v.trim())?;
        rest.trim().is_empty().then_some(s)
    }

    /// A GVariant integer: `8080`, or with its type, `int32 8080`.
    fn gvariant_int(v: &str) -> Option<i64> {
        v.split_whitespace().last()?.parse().ok()
    }

    /// A GVariant array of strings: `['a', 'b']`, or `@as []`.
    fn gvariant_strings(v: &str) -> Vec<String> {
        let v = v.trim().trim_start_matches("@as").trim();
        let Some(mut rest) = v.strip_prefix('[') else { return Vec::new() };
        let mut out = Vec::new();
        loop {
            rest = rest.trim_start();
            let Some((s, after)) = quoted(rest) else { break };
            out.push(s);
            match after.trim_start().strip_prefix(',') {
                Some(r) => rest = r,
                None => break,
            }
        }
        out
    }

    /// The string literal at the start of `v`, unescaped, and what follows.
    fn quoted(v: &str) -> Option<(String, &str)> {
        let mut chars = v.char_indices();
        let (_, q) = chars.next()?;
        if q != '\'' && q != '"' {
            return None;
        }
        let mut out = String::new();
        let mut escaped = false;
        for (i, c) in chars {
            if escaped {
                out.push(match c {
                    'n' => '\n',
                    't' => '\t',
                    other => other,
                });
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                return Some((out, &v[i + c.len_utf8()..]));
            } else {
                out.push(c);
            }
        }
        None
    }
}

/// Reading the Linux settings from the machine.
#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use super::desktop::{self, Found};

    const GSETTINGS: &str = "/usr/bin/gsettings";
    /// How long one reading is used before the sources are read again: a
    /// download looks up every host it reaches.
    const KEEP_FOR: Duration = Duration::from_secs(30);
    /// The most read of `gsettings`' output or of `kioslaverc`.
    const MAX_READ: u64 = 1 << 20;

    fn environment() -> HashMap<String, String> {
        std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect()
    }

    /// `gsettings list-recursively org.gnome.system.proxy`: no shell, the
    /// three variables it needs and nothing else, at most
    /// [`super::GSETTINGS_LIMIT`]. Anything short of a clean exit: `None`.
    fn gsettings(env: &HashMap<String, String>) -> Option<String> {
        if !Path::new(GSETTINGS).is_file() {
            return None;
        }
        let mut cmd = Command::new(GSETTINGS);
        cmd.args(["list-recursively", "org.gnome.system.proxy"])
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for name in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "HOME"] {
            if let Some(v) = env.get(name) {
                cmd.env(name, v);
            }
        }
        let mut child = cmd.spawn().ok()?;
        let Some(out) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        };
        // Read on a thread of its own, so the limit holds even if something
        // keeps the pipe open after gsettings has gone.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.take(MAX_READ).read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
        let deadline = Instant::now() + super::GSETTINGS_LIMIT;
        let bytes = rx.recv_timeout(super::GSETTINGS_LIMIT);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                _ => break None,
            }
        };
        if status.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        match (status, bytes) {
            (Some(s), Ok(b)) if s.success() => Some(String::from_utf8_lossy(&b).into_owned()),
            _ => None,
        }
    }

    /// `kioslaverc`, from `$XDG_CONFIG_HOME` (when absolute), else
    /// `~/.config`.
    fn kioslaverc(env: &HashMap<String, String>) -> Option<String> {
        let config = match env.get("XDG_CONFIG_HOME").map(PathBuf::from) {
            Some(p) if p.is_absolute() => p,
            _ => Some(PathBuf::from(env.get("HOME")?)).filter(|h| h.is_absolute())?.join(".config"),
        };
        let mut bytes = Vec::new();
        std::fs::File::open(config.join("kioslaverc")).ok()?.take(MAX_READ).read_to_end(&mut bytes).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn kept() -> &'static Mutex<Option<(Instant, Found)>> {
        static KEPT: OnceLock<Mutex<Option<(Instant, Found)>>> = OnceLock::new();
        KEPT.get_or_init(|| Mutex::new(None))
    }

    /// The settings, read now (and kept for [`current`]).
    pub(super) fn read() -> Found {
        let env = environment();
        let found = desktop::resolve(&env, || gsettings(&env), || kioslaverc(&env));
        // Which kind of answer, never its contents.
        let kind = match &found {
            Found::Nothing => "none",
            Found::Manual(_) => "manual",
            Found::Automatic(_) => "automatic",
            Found::Unreadable(_) => "unreadable",
        };
        tracing::debug!(kind, "read the system proxy settings");
        *kept().lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), found.clone()));
        found
    }

    /// The settings, as read at most [`KEEP_FOR`] ago.
    pub(super) fn current() -> Found {
        let kept = kept().lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some((at, found)) = kept {
            if at.elapsed() < KEEP_FOR {
                return found;
            }
        }
        read()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_lists_are_read_the_way_windows_writes_them() {
        assert_eq!(pick("proxy.corp:3128", "https"), Some(SystemProxy::Proxy { host: "proxy.corp".into(), port: 3128, socks: false }));
        assert_eq!(
            pick("http=web.corp:80;https=tls.corp:8443;socks=s.corp:1080", "https"),
            Some(SystemProxy::Proxy { host: "tls.corp".into(), port: 8443, socks: false })
        );
        assert_eq!(pick("socks=s.corp:1081", "http"), Some(SystemProxy::Proxy { host: "s.corp".into(), port: 1081, socks: true }));
        assert_eq!(pick("first.corp:8080;second.corp:8080", "http"), Some(SystemProxy::Proxy { host: "first.corp".into(), port: 8080, socks: false }));
        assert_eq!(pick("http://Proxy.Corp:3128/", "http"), Some(SystemProxy::Proxy { host: "proxy.corp".into(), port: 3128, socks: false }));
        assert_eq!(pick("", "http"), None);
        assert_eq!(bypass_rules("*.corp.local;<local> 10.*"), vec!["*.corp.local", "<local>", "10.*"]);
    }

    /// ENG-053: a PAC list is kept whole, in order, for failover.
    #[test]
    fn a_pac_list_is_kept_whole_for_failover() {
        let p = |h: &str, port| SystemProxy::Proxy { host: h.into(), port, socks: false };
        assert_eq!(pick_all("first.corp:8080;second.corp:3128", "http"), vec![p("first.corp", 8080), p("second.corp", 3128)]);
        assert_eq!(pick_all("first.corp:8080; DIRECT", "https"), vec![p("first.corp", 8080), SystemProxy::Direct]);
        assert_eq!(pick_all("PROXY a.corp:1; PROXY b.corp:2; DIRECT; PROXY c.corp:3", "http"), vec![p("a.corp", 1), p("b.corp", 2), SystemProxy::Direct], "nothing after DIRECT");
        assert_eq!(pick_all("a.corp:1;a.corp:1", "http"), vec![p("a.corp", 1)], "no entry twice");
        // Tagged by scheme: one proxy per scheme, as before.
        assert_eq!(pick_all("http=web.corp:80;https=tls.corp:8443", "https"), vec![p("tls.corp", 8443)]);
        assert_eq!(pick_all("", "http"), vec![]);
        assert_eq!(pick_all("SOCKS s.corp:1080; DIRECT", "http"), vec![SystemProxy::Proxy { host: "s.corp".into(), port: 1080, socks: true }, SystemProxy::Direct]);
    }

    #[test]
    fn this_machines_settings_can_be_read() {
        // Whatever they are; reading them must not fail or hang.
        let _ = windows_settings();
        let _ = windows_proxy_for("https://example.com/");
        let _ = system_settings();
        let _ = system_proxy_for("https://example.com/");
    }

    // The Linux sources, from their text: no desktop needed, so these run on
    // every system.

    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn http(host: &str, port: u16) -> SystemProxy {
        SystemProxy::Proxy { host: host.into(), port, socks: false }
    }

    fn none() -> (Vec<SystemProxy>, Vec<String>) {
        (Vec::new(), Vec::new())
    }

    const GNOME_MANUAL: &str = "org.gnome.system.proxy autoconfig-url ''
org.gnome.system.proxy ignore-hosts ['localhost', '127.0.0.0/8', '::1', '*.corp.local']
org.gnome.system.proxy mode 'manual'
org.gnome.system.proxy use-same-proxy true
org.gnome.system.proxy.ftp host ''
org.gnome.system.proxy.ftp port 0
org.gnome.system.proxy.http authentication-password 'hunter2'
org.gnome.system.proxy.http authentication-user 'alice'
org.gnome.system.proxy.http enabled false
org.gnome.system.proxy.http host 'web.corp'
org.gnome.system.proxy.http port 3128
org.gnome.system.proxy.http use-authentication true
org.gnome.system.proxy.https host ''
org.gnome.system.proxy.https port 0
org.gnome.system.proxy.socks host 'socks.corp'
org.gnome.system.proxy.socks port 1080
";

    const KDE_MANUAL: &str = "[$Version]
update_info=kioslave.upd:kioslave-proxy
[Proxy Settings]
NoProxyFor=localhost,.corp.local
ProxyType=1
httpProxy=http://web.corp 3128
httpsProxy[$e]=http://tls.corp:8443
socksProxy=
[Other]
ProxyType=0
";

    #[test]
    fn linux_environment_lowercase_wins_and_an_account_is_never_kept() {
        let found = desktop::from_env(&env(&[
            ("https_proxy", "http://alice:s3cret@tls.corp:8443/"),
            ("HTTPS_PROXY", "http://upper.corp:1"),
            ("HTTP_PROXY", "web.corp:3128"),
        ]));
        assert_eq!(desktop::route(&found, "https://files.example/a?b").unwrap().0, vec![http("tls.corp", 8443)]);
        assert_eq!(desktop::route(&found, "http://files.example/a").unwrap().0, vec![http("web.corp", 3128)]);
        let shown = format!("{found:?} {:?}", desktop::settings(&found));
        assert!(!shown.contains("s3cret") && !shown.contains("alice"), "{shown}");

        // all_proxy serves a scheme with none of its own. SOCKS4 is followed;
        // SOCKS5 and a TLS proxy are refused, never gone around.
        let socks4 = desktop::from_env(&env(&[("ALL_PROXY", "socks4a://s.corp")]));
        assert_eq!(desktop::route(&socks4, "https://x.example/").unwrap().0, vec![SystemProxy::Proxy { host: "s.corp".into(), port: 1080, socks: true }]);
        for refused in ["socks5h://s.corp:1080", "socks://s.corp", "https://tls-proxy.corp"] {
            let found = desktop::from_env(&env(&[("all_proxy", refused)]));
            assert!(desktop::route(&found, "https://x.example/").is_err(), "{refused}");
        }

        // Nothing set: no proxy. Something unreadable: an error that does
        // not repeat it, never a direct connection.
        assert_eq!(desktop::route(&desktop::from_env(&env(&[("no_proxy", "x")])), "https://x.example/").unwrap(), none());
        let bad = desktop::from_env(&env(&[("https_proxy", "gopher://pw-in-here@host:1")]));
        let err = desktop::route(&bad, "https://x.example/").unwrap_err();
        assert!(err.contains("https_proxy") && !err.contains("pw-in-here"), "{err}");
    }

    #[test]
    fn linux_no_proxy_takes_names_suffixes_star_ranges_and_ports() {
        let found = desktop::from_env(&env(&[
            ("http_proxy", "http://proxy.corp:3128"),
            ("https_proxy", "http://proxy.corp:3128"),
            ("no_proxy", "example.com, .corp.local,10.0.0.0/8 ,[::1]:8443,  intranet:8080,192.168.1.5,*.svc"),
        ]));
        let direct = |url: &str| desktop::route(&found, url).unwrap().0.is_empty();
        assert!(direct("https://example.com/"));
        assert!(direct("https://a.b.example.com/"), "a name covers its subdomains");
        assert!(!direct("https://notexample.com/"), "but not a longer name");
        assert!(direct("http://corp.local/") && direct("http://x.corp.local/"));
        assert!(direct("http://10.20.30.40/") && !direct("http://11.0.0.1/"));
        assert!(direct("https://[::1]:8443/"));
        assert!(!direct("https://[::1]:443/"), "only on the port it names");
        assert!(direct("http://intranet:8080/") && !direct("http://intranet/"));
        assert!(direct("http://192.168.1.5/") && direct("http://a.svc/"));
        // The rules without a port reach the engine's own list; one with a
        // port cannot be said there.
        let (_, bypass) = desktop::route(&found, "https://elsewhere.example/").unwrap();
        assert_eq!(bypass, vec![".example.com", ".corp.local", "10.0.0.0/8", "192.168.1.5", ".svc"]);
        // `*` alone: everything direct.
        let all = desktop::from_env(&env(&[("http_proxy", "proxy.corp:1"), ("NO_PROXY", "*")]));
        assert!(desktop::route(&all, "http://anything.example/").unwrap().0.is_empty());
        // Entries that are not one are dropped, not guessed at.
        assert_eq!(desktop::exception("10.0.0.0/99"), None);
        assert_eq!(desktop::exception("bad host"), None);
    }

    #[test]
    fn linux_gnome_settings_are_read_from_gsettings_text() {
        let found = desktop::from_gnome(GNOME_MANUAL);
        // No HTTPS proxy of its own: the HTTP one serves https addresses.
        assert_eq!(desktop::route(&found, "https://files.example/").unwrap().0, vec![http("web.corp", 3128)]);
        assert_eq!(desktop::route(&found, "http://files.example/").unwrap().0, vec![http("web.corp", 3128)]);
        // Anything else would take the SOCKS proxy, which is SOCKS5.
        assert!(desktop::route(&found, "ftp://files.example/").is_err());
        for local in ["http://localhost/", "http://127.0.0.9/", "http://[::1]/", "https://build.corp.local/"] {
            assert!(desktop::route(&found, local).unwrap().0.is_empty(), "{local}");
        }
        let shown = format!("{found:?} {:?}", desktop::settings(&found));
        assert!(!shown.contains("hunter2") && !shown.contains("alice"), "{shown}");
        // What the import form gets.
        let s = desktop::settings(&found);
        assert_eq!(pick(s.proxy.as_deref().unwrap(), "https"), Some(http("web.corp", 3128)));
        assert_eq!(bypass_rules(s.bypass.as_deref().unwrap()), vec![".localhost", "127.0.0.0/8", "::1", ".corp.local"]);
        assert!(s.unsupported.is_some(), "the SOCKS5 proxy is named as not followed");

        // `none` says nothing here; `auto` is refused, its script never fetched.
        assert_eq!(desktop::from_gnome("org.gnome.system.proxy mode 'none'\n"), desktop::Found::Nothing);
        let auto = desktop::from_gnome("org.gnome.system.proxy autoconfig-url 'http://wpad.corp/proxy.pac'\norg.gnome.system.proxy mode 'auto'\n");
        assert!(desktop::route(&auto, "https://files.example/").is_err());
        let s = desktop::settings(&auto);
        assert_eq!((s.auto_config_url.as_deref(), s.auto_detect), (Some("http://wpad.corp/proxy.pac"), false));
        assert!(desktop::settings(&desktop::from_gnome("org.gnome.system.proxy mode 'auto'\n")).auto_detect);
        // An empty list, as gsettings prints one.
        let empty = GNOME_MANUAL.replace("['localhost', '127.0.0.0/8', '::1', '*.corp.local']", "@as []");
        assert_eq!(desktop::settings(&desktop::from_gnome(&empty)).bypass, None);
    }

    #[test]
    fn linux_kde_settings_are_read_from_kioslaverc() {
        let found = desktop::from_kde(KDE_MANUAL);
        assert_eq!(desktop::route(&found, "https://files.example/").unwrap().0, vec![http("tls.corp", 8443)]);
        assert_eq!(desktop::route(&found, "http://files.example/").unwrap().0, vec![http("web.corp", 3128)]);
        assert!(desktop::route(&found, "https://localhost/").unwrap().0.is_empty());
        assert!(desktop::route(&found, "https://y.corp.local/").unwrap().0.is_empty());

        // Reversed: the list names the only hosts that use the proxy.
        let reversed = desktop::from_kde(&KDE_MANUAL.replace("ProxyType=1", "ProxyType=1\nReversedException=true"));
        assert_eq!(desktop::route(&reversed, "https://y.corp.local/").unwrap().0, vec![http("tls.corp", 8443)]);
        assert_eq!(desktop::route(&reversed, "https://example.org/").unwrap(), none());
        assert!(desktop::settings(&reversed).proxy.is_none() && desktop::settings(&reversed).unsupported.is_some());

        // A script (2) or discovery (3): refused. The environment (4) was
        // read first; none (0): nothing.
        let script = desktop::from_kde("[Proxy Settings]\nProxyType=2\nProxy Config Script=http://wpad.corp/p.pac\n");
        assert!(desktop::route(&script, "https://files.example/").is_err());
        assert_eq!(desktop::settings(&script).auto_config_url.as_deref(), Some("http://wpad.corp/p.pac"));
        assert!(desktop::route(&desktop::from_kde("[Proxy Settings]\nProxyType=3\n"), "https://f.example/").is_err());
        assert_eq!(desktop::from_kde("[Proxy Settings]\nProxyType=4\nhttpProxy=HTTP_PROXY\n"), desktop::Found::Nothing);
        assert_eq!(desktop::from_kde("[Proxy Settings]\nProxyType=0\n"), desktop::Found::Nothing);
        assert_eq!(desktop::from_kde("[Other]\nProxyType=1\nhttpProxy=http://x 1\n"), desktop::Found::Nothing);
    }

    #[test]
    fn linux_sources_are_asked_in_order_environment_gnome_kde() {
        use std::cell::Cell;
        let asked = Cell::new(false);
        let mark = || {
            asked.set(true);
            Some(GNOME_MANUAL.to_string())
        };
        let found = desktop::resolve(&env(&[("https_proxy", "http://env.corp:1")]), mark, || -> Option<String> { panic!("KDE is not read") });
        assert!(!asked.get(), "the environment answers alone");
        assert_eq!(desktop::route(&found, "https://f.example/").unwrap().0, vec![http("env.corp", 1)]);

        let found = desktop::resolve(&env(&[]), || Some(GNOME_MANUAL.into()), || -> Option<String> { panic!("KDE is not read when GNOME answers") });
        assert_eq!(desktop::route(&found, "https://f.example/").unwrap().0, vec![http("web.corp", 3128)]);

        let found = desktop::resolve(&env(&[]), || Some("org.gnome.system.proxy mode 'none'\n".into()), || Some(KDE_MANUAL.into()));
        assert_eq!(desktop::route(&found, "https://f.example/").unwrap().0, vec![http("tls.corp", 8443)]);

        assert_eq!(desktop::resolve(&env(&[]), || None, || None), desktop::Found::Nothing);
    }
}
