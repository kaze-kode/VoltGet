// SPDX-License-Identifier: AGPL-3.0-only
//! Real public sources, by hand: what the universal resolver understands of
//! each. Never part of the automated suite (it is ignored, and needs the
//! internet and a list of addresses), and it never downloads a file: one
//! probe of a byte, the pages the resolver reads, and one probe of the link
//! it settles on.
//!
//! ```text
//! VOLTGET_LIVE_FILE=urls.txt cargo test --offline -p voltget-core --test live_sources -- --ignored --nocapture
//! ```
//!
//! `urls.txt` holds one `label | address [| page it came from]` per line. The report names each
//! source by its label and says how it behaved; it never prints a link the
//! resolver found (they are signed, and personal), a query or a token.

use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

use voltget_core::net::context::RequestContext;
use voltget_core::net::InterfaceClient;
use voltget_core::source::classify::{file_expected, is_page, looks_temporary};
use voltget_core::source::{Need, UniversalResolver};

fn host(url: &str) -> String {
    url.parse::<http::Uri>().ok().and_then(|u| u.host().map(str::to_string)).unwrap_or_default()
}

#[tokio::test]
#[ignore = "reaches the public internet; run by hand with VOLTGET_LIVE_FILE"]
async fn what_the_universal_resolver_understands_of_real_sources() {
    let Ok(list) = std::env::var("VOLTGET_LIVE_FILE") else { return };
    let text = std::fs::read_to_string(list).expect("the list of addresses");
    let adapters = voltget_core::interfaces::enumerate().expect("adapters");
    let wanted = std::env::var("VOLTGET_LIVE_ADAPTER").ok();
    let adapter = adapters
        .into_iter()
        .filter(|a| a.is_usable() && a.has_gateway)
        .find(|a| wanted.as_deref().is_none_or(|w| a.name.eq_ignore_ascii_case(w)))
        .expect("a usable adapter");
    println!("adapter: {}", adapter.name);
    let tls = voltget_core::net::tls::client_config().unwrap();
    let client = Arc::new(InterfaceClient::new(Arc::new(adapter), tls, Default::default(), Arc::new(AtomicU64::new(1))));
    let clients = vec![client.clone()];

    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let mut cols = line.split('|').map(str::trim);
        let (label, url, referer) = (cols.next().unwrap_or("?"), cols.next().unwrap_or(""), cols.next().filter(|r| !r.is_empty()));
        let mut ctx = RequestContext::for_url(url).unwrap_or_default();
        ctx.referer = referer.map(str::to_string);
        let probed = tokio::time::timeout(Duration::from_secs(30), voltget_core::session::probe_http_at_once(&clients, url, &ctx)).await;
        let outcome = match probed {
            Ok(Ok((o, _, _))) => o,
            Ok(Err(e)) => {
                println!("{label}: probe failed: {}", voltget_core::redact::urls(&e.to_string()));
                continue;
            }
            Err(_) => {
                println!("{label}: probe timed out");
                continue;
            }
        };
        let final_url = &outcome.identity.final_url;
        let redirected = outcome.redirect_chain.len() > 1;
        let page = is_page(&outcome);
        println!(
            "{label}: first answer: {} | redirects {} (to {}) | ranges {} | size {} | validator {} | temporary link {} | file expected {} | named {}",
            if page { "a page" } else { "a file" },
            outcome.redirect_chain.len().saturating_sub(1),
            if redirected { if host(final_url) == host(url) { "same host".to_string() } else { format!("another host: {}", host(final_url)) } } else { "-".to_string() },
            outcome.range_support.allows_segmentation(),
            outcome.identity.size,
            outcome.identity.validator.describe(),
            looks_temporary(final_url),
            file_expected(url),
            outcome.suggested_file_name.is_some(),
        );
        // A page is read for its file; a file is left alone unless a page
        // it came from was given, to see what that page offers.
        if !page && referer.is_none() {
            continue;
        }
        let resolver = UniversalResolver::new(url).origin_page(referer);
        let started = std::time::Instant::now();
        match tokio::time::timeout(Duration::from_secs(60), resolver.resolve_through(&client, &ctx, Need::Certain, &[])).await {
            Ok(Ok(found)) => {
                let again = voltget_core::probe::probe(&client, &found.url, &ctx).await;
                match again {
                    Ok(o) => println!(
                        "{label}: resolved by stage {} with {} confidence in {} ms | the link: host {} | ranges {} | size {} | validator {} | temporary {} | named {}",
                        found.stage,
                        found.confidence.as_str(),
                        started.elapsed().as_millis(),
                        host(&o.identity.final_url),
                        o.range_support.allows_segmentation(),
                        o.identity.size,
                        o.identity.validator.describe(),
                        looks_temporary(&o.identity.final_url) || host(&o.identity.final_url) != host(url),
                        o.suggested_file_name.is_some(),
                    ),
                    Err(e) => println!("{label}: resolved by stage {}, but its link failed a probe: {}", found.stage, voltget_core::redact::urls(&e.to_string())),
                }
            }
            Ok(Err(e)) => println!("{label}: not resolved: {} ({}) in {} ms", e.as_str(), e.describe(), started.elapsed().as_millis()),
            Err(_) => println!("{label}: resolution timed out"),
        }
    }
}
