// SPDX-License-Identifier: AGPL-3.0-only
//! Headless driver, diagnostics and benchmark harness for the VoltGet core.
//!
//! This exists so multi-link can be *checked* rather than believed. In
//! particular `voltget diag` prints, for every connection the engine opened, the
//! local source address the kernel actually assigned it — which can be
//! corroborated from outside the process with `netstat -no`, Resource Monitor,
//! or a packet capture.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{self, InterfaceId, NetInterface};
use voltget_core::net::context::RequestContext;
use voltget_core::net::{ClientConfigOpts, InterfaceClient};
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::telemetry::ProgressSnapshot;

/// Printing that outlives its reader: `voltget list | head` closes the pipe while lines are left, where the
/// standard macros panic.
macro_rules! println {
    ($($t:tt)*) => {{ use std::io::Write as _; let _ = writeln!(std::io::stdout(), $($t)*); }};
}
macro_rules! print {
    ($($t:tt)*) => {{ use std::io::Write as _; let _ = write!(std::io::stdout(), $($t)*); }};
}
macro_rules! eprint {
    ($($t:tt)*) => {{ use std::io::Write as _; let _ = write!(std::io::stderr(), $($t)*); }};
}
macro_rules! eprintln {
    ($($t:tt)*) => {{ use std::io::Write as _; let _ = writeln!(std::io::stderr(), $($t)*); }};
}

mod control;
mod mcp;
mod mcp_tools;

/// DLLs from System32 only, from the first line (audit run 3, F4; as VoltGet
/// Setup, SEC-07): a DLL beside voltget-cli.exe is never loaded, even if the
/// folder it was installed in held one it did not place. Static imports:
/// /DEPENDENTLOADFLAG:0x800 (build.rs).
#[cfg(windows)]
fn load_dlls_from_system32_only() {
    #[link(name = "kernel32")]
    extern "system" {
        fn SetDefaultDllDirectories(flags: u32) -> i32;
    }
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    // SAFETY: a process-wide setting with no pointers.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
}

fn main() {
    #[cfg(windows)]
    load_dlls_from_system32_only();
    // Round 97: the command runs as a task on a worker with an 8 MiB stack,
    // not polled on the main thread (1 MiB on Windows), where `bench`'s
    // engine futures overflowed it (0xC00000FD, found by the C1 test).
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(8 * 1024 * 1024)
        .build()
        .expect("tokio runtime");
    let code = rt.block_on(async { tokio::spawn(run()).await.unwrap_or(101) });
    std::process::exit(code);
}

/// The program's own name: `voltget-cli` as installed, `voltget` as built.
fn program_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "voltget".into())
}

fn usage() -> i32 {
    let text = format!("{}\n\n{}", r#"voltget — VoltGet from the command line, by KazeKode

USAGE:
  voltget interfaces                       List adapters and why each is or is not usable
  voltget probe   <url>                    Ask each adapter whether the origin serves ranges
  voltget get     <url> -o <file> [opts]   Download
  voltget diag    <url> -o <file> [opts]   Download and print per-connection binding evidence
  voltget bench   <url> -o <file> [opts]   Single-link vs multi-link comparison
  voltget --version                        This program's version (exit 0)

OPTIONS:
  -o, --out <path>        Destination file
  -i, --interface <name>  Use this adapter (repeatable). Default: all eligible
      --sha256 <hex>      Verify the finished file
      --json              Machine-readable output
      --report <file>     Write the full download summary there (diagnostics)
      --cookie <value>    Cookie header (sent only to the origin it was scoped to)

NOTES:
  Aggregation needs an origin that serves HTTP byte ranges. When it does not,
  the engine says so and uses a single stream; it never reports links as bonded
  that are not carrying bytes."#, control::usage());
    eprintln!("{}", named(&text).replacen("voltget ", &format!("{} ", program_name()), 1));
    2
}

/// `text` with every example line naming the program as it was run.
pub(crate) fn named(text: &str) -> String {
    let name = program_name();
    text.replace("  voltget ", &format!("  {name} ")).replace("(see voltget help)", &format!("(see {name} help)"))
}

async fn run() -> i32 {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("VOLTGET_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return usage();
    }

    match args[0].as_str() {
        "interfaces" => cmd_interfaces(args.contains(&"--json".to_string())),
        // Round 97 (C4): probe takes the address only; anything after it is
        // refused, not ignored.
        "probe" => match (args.get(1), args.get(2)) {
            (Some(url), None) => cmd_probe(url).await,
            (Some(_), Some(other)) => {
                eprintln!("error: unknown option {other:?} (probe takes an address only)");
                usage()
            }
            (None, _) => usage(),
        },
        "get" | "diag" | "bench" => {
            let Some(url) = args.get(1) else { return usage() };
            let opts = match parse_opts(&args[2..]) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("error: {e}");
                    return usage();
                }
            };
            let Some(out) = opts.out.clone() else {
                eprintln!("error: -o/--out is required");
                return usage();
            };
            // Round 97 (C4): bench prints its table only; a switch it would
            // ignore is refused.
            if args[0] == "bench" && (opts.json || opts.report.is_some()) {
                eprintln!("error: --json and --report are not available for bench");
                return usage();
            }
            match args[0].as_str() {
                "get" => cmd_get(url, out, opts, false).await,
                "diag" => cmd_get(url, out, opts, true).await,
                _ => cmd_bench(url, out, opts).await,
            }
        }
        "-h" | "--help" | "help" => usage(),
        // This program's own version, without asking the app (`version` asks
        // the running VoltGet for its own).
        "-V" | "--version" => {
            println!("{} {}", program_name(), env!("CARGO_PKG_VERSION"));
            0
        }
        // For the uninstaller's "delete the application data": the staging
        // folders a data folder made on other volumes. Not in the usage text;
        // it touches nothing but VoltGet's own staging folders.
        "remove-staging" => match (args.get(1).map(String::as_str), args.get(2)) {
            (Some("--data"), Some(dir)) => {
                for d in voltget_core::storage::remove_recorded_staging(std::path::Path::new(dir)) {
                    println!("removed {}", d.display());
                }
                0
            }
            _ => usage(),
        },
        cmd if control::COMMANDS.contains(&cmd) => control::run(&args).await,
        other => {
            eprintln!("error: unknown command {other:?}");
            usage()
        }
    }
}

#[derive(Default)]
struct Opts {
    out: Option<PathBuf>,
    interfaces: Vec<String>,
    sha256: Option<String>,
    json: bool,
    cookie: Option<String>,
    report: Option<PathBuf>,
}

fn parse_opts(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--out" => {
                o.out = Some(PathBuf::from(
                    args.get(i + 1).ok_or("--out needs a value")?,
                ));
                i += 2;
            }
            "-i" | "--interface" => {
                o.interfaces
                    .push(args.get(i + 1).ok_or("--interface needs a value")?.clone());
                i += 2;
            }
            "--sha256" => {
                o.sha256 = Some(args.get(i + 1).ok_or("--sha256 needs a value")?.clone());
                i += 2;
            }
            "--cookie" => {
                o.cookie = Some(args.get(i + 1).ok_or("--cookie needs a value")?.clone());
                i += 2;
            }
            "--json" => {
                o.json = true;
                i += 1;
            }
            "--report" => {
                o.report = Some(PathBuf::from(args.get(i + 1).ok_or("--report needs a value")?));
                i += 2;
            }
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    Ok(o)
}

/// What downloads use when no adapter is named: the VPN alone while it is the
/// way out, as in the application (A-01), else every network card fit for it.
fn default_set(all: Vec<NetInterface>, routes: interfaces::DefaultRoutes) -> Vec<Arc<NetInterface>> {
    if let Some(tunnel) = routes.tunnel(&all) {
        return vec![Arc::new(tunnel.clone())];
    }
    all.into_iter().filter(|i| i.eligible_by_default()).map(Arc::new).collect()
}

/// The way out, and the adapters to judge it by. Asked for in this order, and
/// listed once more when the list does not know the way out's adapter: a VPN
/// that connects between the two would be missing, and gone round (A-01).
fn routes_and_adapters(
    ask: impl FnOnce() -> interfaces::DefaultRoutes,
    mut list: impl FnMut() -> Result<Vec<NetInterface>, String>,
) -> Result<(interfaces::DefaultRoutes, Vec<NetInterface>), String> {
    let routes = ask();
    let mut all = list()?;
    if routes.unknown_to(&all) {
        all = list()?;
    }
    Ok((routes, all))
}

/// Adapters the user asked for, or the sensible default set.
fn select_interfaces(names: &[String]) -> Result<Vec<Arc<NetInterface>>, String> {
    let list = || interfaces::enumerate().map_err(|e| e.to_string());
    let chosen: Vec<Arc<NetInterface>> = if names.is_empty() {
        let (routes, all) = routes_and_adapters(interfaces::default_routes, list)?;
        default_set(all, routes)
    } else {
        let all = list()?;
        let mut out = Vec::new();
        for want in names {
            let found = all
                .iter()
                .find(|i| i.name.eq_ignore_ascii_case(want))
                .ok_or_else(|| format!("no adapter named {want:?}"))?;
            if !found.is_usable() {
                return Err(format!(
                    "adapter {:?} is not usable (up={}, gateway={})",
                    want,
                    found.oper_state.is_up(),
                    found.has_gateway
                ));
            }
            out.push(Arc::new(found.clone()));
        }
        out
    };
    if chosen.is_empty() {
        return Err("no usable adapter found".into());
    }
    Ok(chosen)
}

fn cmd_interfaces(json: bool) -> i32 {
    let all = match interfaces::enumerate() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&all).unwrap());
        return 0;
    }
    println!(
        "{:<5} {:<30} {:<10} {:<18} {:<8} NOTE",
        "IDX", "NAME", "KIND", "SOURCE IP", "USABLE"
    );
    for i in &all {
        // Say *why* an adapter is unusable; "not usable" alone is useless when
        // a user is trying to work out why bonding did not engage.
        let note = if !i.oper_state.is_up() {
            "link down".to_string()
        } else if i.ipv4.is_empty() && i.ipv6.is_empty() {
            "no address".to_string()
        } else if !i.has_gateway {
            "no default gateway — cannot reach an origin".to_string()
        } else if !i.eligible_by_default() {
            format!("{} — not bonded by default, select explicitly", i.kind.as_str())
        } else {
            format!("metered: {:?}", i.metered_hint)
        };
        println!(
            "{:<5} {:<30} {:<10} {:<18} {:<8} {}",
            i.id.if_index,
            truncate(&i.name, 30),
            i.kind.as_str(),
            i.primary_ipv4().map(|a| a.to_string()).unwrap_or_else(|| "-".into()),
            i.is_usable(),
            note
        );
    }
    0
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n - 1).collect::<String>() + "…"
    }
}

async fn cmd_probe(url: &str) -> i32 {
    let ifaces = match select_interfaces(&[]) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let tls = match voltget_core::net::tls::client_config() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let ctx = match RequestContext::for_url(url) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let counter = Arc::new(std::sync::atomic::AtomicU64::new(1));

    let mut any = false;
    for iface in ifaces {
        let client = InterfaceClient::new(
            iface.clone(),
            tls.clone(),
            ClientConfigOpts::default(),
            counter.clone(),
        );
        print!("{:<24} ", truncate(&iface.name, 24));
        match voltget_core::probe::probe(&client, url, &ctx).await {
            Ok(o) => {
                any = true;
                println!(
                    "OK  size={:<12} ranges={:<5} {}",
                    o.identity.size,
                    o.range_support.allows_segmentation(),
                    o.identity.validator.describe()
                );
                if o.redirect_chain.len() > 1 {
                    println!("{:<24}     redirects: {}", "", redirects_line(&o.redirect_chain));
                }
                for p in client.binding_proofs().await {
                    println!(
                        "{:<24}     conn#{} {} -> {}",
                        "", p.connection_id, p.actual_local, p.dest
                    );
                }
            }
            Err(e) => println!("FAIL {e}"),
        }
    }
    if !any {
        eprintln!("\nno adapter could reach this origin");
        return 1;
    }
    0
}

/// A probe's redirect chain as printed: every hop cut down to where it
/// pointed, as errors are, so a signed link or a login in it is never shown
/// on screen or in a pasted log (O-API-D4).
fn redirects_line(chain: &[String]) -> String {
    chain.iter().map(|u| voltget_core::redact::urls(u)).collect::<Vec<_>>().join(" -> ")
}

async fn cmd_get(url: &str, out: PathBuf, opts: Opts, diag: bool) -> i32 {
    let ifaces = match select_interfaces(&opts.interfaces) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let mut req = match DownloadRequest::new(url, &out) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    req.expected_sha256 = opts.sha256.clone();
    if let Some(c) = &opts.cookie {
        req.context = RequestContext::for_url(url).unwrap().with_cookie(c.clone());
    }

    eprintln!("adapters:");
    for i in &ifaces {
        eprintln!(
            "  {:<24} {} ({})",
            truncate(&i.name, 24),
            i.primary_ipv4().map(|a| a.to_string()).unwrap_or_else(|| "-".into()),
            i.kind.as_str()
        );
    }

    let session = match DownloadSession::prepare(req, SessionConfig::default(), ifaces.clone()).await
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    eprintln!(
        "size {} bytes, ranges={}, {}",
        session.identity().size,
        session.range_support().allows_segmentation(),
        session.range_support().user_reason()
    );
    if session.restored_bytes() > 0 {
        eprintln!("resuming: {} bytes already on disk", session.restored_bytes());
    }

    let json = opts.json;
    let report = opts.report.clone();
    let started = Instant::now();
    let result = session
        .run(move |s: ProgressSnapshot| {
            if json {
                if let Ok(j) = serde_json::to_string(&s) {
                    println!("{j}");
                }
                return;
            }
            let per: Vec<String> = s
                .links
                .iter()
                .map(|l| format!("{}={:.1}MB/s", truncate(&l.name, 10), l.instant_bps as f64 / 1e6))
                .collect();
            eprint!(
                "\r{:>5.1}%  total {:>7.2} MB/s  [{}]  links active {}   ",
                s.percent(),
                s.aggregate_bps as f64 / 1e6,
                per.join(" "),
                s.contributing_links()
            );
        })
        .await;

    eprintln!();
    match result {
        Ok(summary) => {
            let secs = started.elapsed().as_secs_f64();
            if let Some(path) = &report {
                if let Err(e) = std::fs::write(path, format!("{summary:#?}")) {
                    eprintln!("could not write the report to {}: {e}", path.display());
                }
            }
            eprintln!(
                "done: {} bytes in {:.2}s ({:.2} MB/s average)",
                summary.total_bytes,
                secs,
                summary.average_bps() / 1e6
            );
            // Another name than asked for when a file was there already.
            eprintln!("saved as {}", summary.destination.display());
            eprintln!("per adapter:");
            for (id, bytes) in &summary.per_interface_bytes {
                let name = ifaces
                    .iter()
                    .find(|i| i.id == *id)
                    .map(|i| i.name.clone())
                    .unwrap_or_else(|| id.to_string());
                let pct = 100.0 * *bytes as f64 / summary.total_bytes.max(1) as f64;
                eprintln!("  {:<24} {:>12} bytes  {:>5.1}%", truncate(&name, 24), bytes, pct);
            }
            // State plainly whether aggregation actually happened.
            if summary.contributing_interfaces() >= 2 {
                eprintln!(
                    "multi-link: YES — {} adapters carried bytes",
                    summary.contributing_interfaces()
                );
            } else {
                eprintln!(
                    "multi-link: NO — {}",
                    summary
                        .single_link_reason
                        .clone()
                        .unwrap_or_else(|| "only one adapter carried bytes".into())
                );
            }
            if let Some(h) = &summary.sha256 {
                eprintln!("sha256 verified: {h}");
            }
            if diag {
                // The per-connection binding proofs are in the debug log, not
                // here: say where, rather than print an empty table.
                eprintln!("\n--- connection binding evidence ---");
                eprintln!("Each connection's adapter binding is logged as it is made: run with VOLTGET_LOG=debug to see it.");
                eprintln!("Cross-check with: netstat -no | findstr <port>");
            }
            0
        }
        Err(e) => {
            eprintln!("failed: {e}");
            1
        }
    }
}

/// Single-link vs multi-link, same origin, same file, run back to back.
async fn cmd_bench(url: &str, out: PathBuf, opts: Opts) -> i32 {
    // It writes the file again for every run: never one that was there before.
    if voltget_core::naming::path_in_use(&out) {
        eprintln!("error: {} already exists, or an unfinished download is there; name a file that does not", out.display());
        return 1;
    }
    let ifaces = match select_interfaces(&opts.interfaces) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if ifaces.len() < 2 {
        eprintln!("bench needs at least 2 adapters; found {}", ifaces.len());
        return 1;
    }

    eprintln!("benchmark: {url}");
    let mut rows: Vec<(String, f64, f64, BTreeMap<InterfaceId, u64>)> = Vec::new();

    // Each adapter alone, then all together. Runs are sequential so they never
    // compete for the same link — concurrent runs would understate both.
    // Round 97 (C1): a run that failed makes the comparison incomplete, so
    // the command fails (exit 1) after printing what it has.
    let mut failed = 0;
    let mut last: Made = None;
    for single in &ifaces {
        let label = format!("single: {}", single.name);
        match one_run(url, &out, &mut last, vec![single.clone()], opts.sha256.clone(), opts.cookie.clone()).await {
            Ok((secs, bps, per)) => rows.push((label, secs, bps, per)),
            Err(e) => {
                failed += 1;
                eprintln!("  {label}: FAILED {e}");
            }
        }
    }
    let label = format!("multi: {} adapters", ifaces.len());
    match one_run(url, &out, &mut last, ifaces.clone(), opts.sha256.clone(), opts.cookie.clone()).await {
        Ok((secs, bps, per)) => rows.push((label, secs, bps, per)),
        Err(e) => {
            failed += 1;
            eprintln!("  {label}: FAILED {e}");
        }
    }

    println!("\n{:<34} {:>9} {:>12}  PER-ADAPTER BYTES", "SCENARIO", "SECONDS", "MB/s");
    for (label, secs, bps, per) in &rows {
        let detail: Vec<String> = per
            .iter()
            .filter(|(_, b)| **b > 0)
            .map(|(id, b)| {
                let n = ifaces
                    .iter()
                    .find(|i| i.id == *id)
                    .map(|i| i.name.clone())
                    .unwrap_or_else(|| id.to_string());
                format!("{n}={b}")
            })
            .collect();
        println!(
            "{:<34} {:>9.2} {:>12.2}  {}",
            label,
            secs,
            bps / 1e6,
            detail.join(" ")
        );
    }
    println!(
        "\nNote: aggregation can only exceed the fastest single link when the origin\n\
         and its path can supply more than that link alone. A tie means the origin\n\
         was the bottleneck, not that multi-link failed."
    );
    if failed > 0 {
        eprintln!("{failed} run(s) failed: the comparison is incomplete");
        return 1;
    }
    0
}

/// The file the last run of a bench made: where, and which file it is.
type Made = Option<(PathBuf, voltget_core::resume::PublishedFile)>;

type RunResult = Result<(f64, f64, BTreeMap<InterfaceId, u64>), String>;

async fn one_run(
    url: &str,
    out: &PathBuf,
    last: &mut Made,
    ifaces: Vec<Arc<NetInterface>>,
    sha: Option<String>,
    cookie: Option<String>,
) -> RunResult {
    // Always start from scratch so a previous run's bytes cannot flatter this
    // one. Only the file that run made goes.
    if let Some((path, file)) = last.take() {
        if file.is(&path) {
            let _ = std::fs::remove_file(path);
        }
    }
    let store = voltget_core::resume::ResumeStore::for_destination(out);
    let _ = store.clear().await;

    let mut req = DownloadRequest::new(url, out).map_err(|e| e.to_string())?;
    req.expected_sha256 = sha;
    // Round 97 (C4): the documented --cookie reaches every run.
    if let Some(c) = cookie {
        req.context = RequestContext::for_url(url).map_err(|e| e.to_string())?.with_cookie(c);
    }
    let session = DownloadSession::prepare(req, SessionConfig::default(), ifaces)
        .await
        .map_err(|e| e.to_string())?;
    let t0 = Instant::now();
    let summary = session.run(|_| {}).await.map_err(|e| e.to_string())?;
    let secs = t0.elapsed().as_secs_f64().max(1e-9);
    *last = voltget_core::resume::PublishedFile::of(&summary.destination).map(|file| (summary.destination.clone(), file));
    Ok((
        secs,
        summary.total_bytes as f64 / secs,
        summary.per_interface_bytes,
    ))
}

#[allow(dead_code)]
fn fmt_duration(d: Duration) -> String {
    format!("{:.1}s", d.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use voltget_core::interfaces::{DefaultRoutes, InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};

    fn adapter(index: u32, name: &str, kind: InterfaceKind) -> NetInterface {
        NetInterface {
            id: InterfaceId::new(index),
            ipv6_if_index: index,
            name: name.into(),
            description: format!("{name} (test)"),
            kind,
            oper_state: OperState::Up,
            ipv4: vec![std::net::Ipv4Addr::new(10, 0, 0, index as u8)],
            ipv6: vec![],
            has_gateway: true,
            link_speed_bps: None,
            mtu: Some(1500),
            metered_hint: MeteredHint::Unknown,
        }
    }

    /// A-01: a VPN that connects while the command line looks is not gone
    /// round: the way out is asked for first, and the adapters are listed
    /// again when the list does not know it.
    #[test]
    fn a_vpn_that_connects_just_now_is_in_the_list_it_is_judged_by() {
        let (asked, listed) = (std::cell::Cell::new(false), std::cell::Cell::new(0));
        let ask = || {
            asked.set(true);
            DefaultRoutes { v4: Some(7), v6: None }
        };
        let list = || {
            assert!(asked.get(), "a list older than the answer");
            listed.set(listed.get() + 1);
            let mut all = vec![adapter(2, "eth0", InterfaceKind::Ethernet)];
            if listed.get() > 1 {
                all.push(adapter(7, "wg0", InterfaceKind::Vpn));
            }
            Ok(all)
        };
        let (routes, all) = super::routes_and_adapters(ask, list).unwrap();
        assert_eq!(super::default_set(all, routes).iter().map(|i| i.id.if_index).collect::<Vec<_>>(), [7]);
        assert_eq!(listed.get(), 2);
        // One that is known is listed once.
        let once = std::cell::Cell::new(0);
        let list = || {
            once.set(once.get() + 1);
            Ok(vec![adapter(2, "eth0", InterfaceKind::Ethernet)])
        };
        super::routes_and_adapters(|| DefaultRoutes { v4: Some(2), v6: None }, list).unwrap();
        assert_eq!(once.get(), 1);
    }

    /// A-01: with no adapter named, a download goes by the VPN while that is
    /// the way out, and by the network cards otherwise.
    #[test]
    fn a_vpn_that_is_the_way_out_is_the_only_adapter_used() {
        let all = vec![adapter(2, "eth0", InterfaceKind::Ethernet), adapter(3, "wlan0", InterfaceKind::WiFi), adapter(7, "wg0", InterfaceKind::Vpn)];
        let used = |v4: Option<u32>| super::default_set(all.clone(), DefaultRoutes { v4, v6: None }).iter().map(|i| i.id.if_index).collect::<Vec<_>>();
        assert_eq!(used(Some(7)), [7]);
        assert_eq!(used(Some(2)), [2, 3]);
        assert_eq!(used(None), [2, 3]);
    }

    #[test]
    fn a_probes_redirect_chain_shows_no_signature_or_login() {
        let chain = vec![
            "https://alice:pa55@files.example/get/7".to_string(),
            "https://cdn.example/7/a.iso?X-Amz-Signature=SECRET&X-Amz-Expires=60".to_string(),
        ];
        let line = super::redirects_line(&chain);
        assert!(!line.contains("SECRET") && !line.contains("pa55") && !line.contains("alice"), "{line}");
        assert_eq!(line, "https://files.example/… -> https://cdn.example/…");
    }
}
