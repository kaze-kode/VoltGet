// SPDX-License-Identifier: AGPL-3.0-only
//! Uploads through the Core's client (K9 a, b): a body read from its source
//! as the connection takes it, never resent by the transport, with progress
//! timeouts, cancellation, and the adapter chosen per request.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::{ClientConfigOpts, InterfaceClient, UploadBody};

const MIB: usize = 1024 * 1024;

fn adapter(id: u32, ip: &str) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(id),
        ipv6_if_index: id,
        name: format!("Link{id}"),
        description: "synthetic test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec![ip.parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })
}

fn client_on(iface: Arc<NetInterface>, request_timeout: Duration) -> InterfaceClient {
    let tls = voltget_core::net::tls::client_config().unwrap();
    let opts = ClientConfigOpts { request_timeout, ..Default::default() };
    InterfaceClient::new(iface, tls, opts, Arc::new(AtomicU64::new(0)))
}

fn client(request_timeout: Duration) -> InterfaceClient {
    client_on(adapter(9401, "127.0.0.1"), request_timeout)
}

fn put(url: &str, body: UploadBody) -> http::Request<UploadBody> {
    let len = body.len();
    http::Request::put(url).header(http::header::CONTENT_LENGTH, len).body(body).unwrap()
}

/// `len` bytes in memory, as an upload's source.
fn source(len: usize) -> UploadBody {
    UploadBody::new(std::io::Cursor::new(vec![0x5a; len]), len as u64)
}

/// A server that takes a request's head and then reads nothing more, as a
/// stuck or overloaded one does. Runs until the test ends.
async fn never_reads() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut head = [0u8; 4096];
                let _ = s.read(&mut head).await;
                tokio::time::sleep(Duration::from_secs(3600)).await;
                drop(s);
            });
        }
    });
    format!("http://{addr}/up")
}

async fn eventually(what: &str, within: Duration, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + within;
    while !cond() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_that_stops_moving_is_stalled_not_cut_for_being_large() {
    let url = never_reads().await;
    let c = client(Duration::from_millis(600));
    let started = Instant::now();
    let e = c.send_upload(put(&url, source(64 * MIB))).await.err().expect("a server that reads nothing never answers");
    assert!(matches!(e, voltget_core::Error::Stalled(_)), "{e}");
    assert!(started.elapsed() < Duration::from_secs(10), "given up once it stopped moving: {:?}", started.elapsed());
    eventually("the stalled connection is closed", Duration::from_secs(5), || c.open_connections().load(Ordering::Relaxed) == 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_stops_the_body_and_the_request_together() {
    let url = never_reads().await;
    let c = client(Duration::from_secs(60));
    let cancel = Arc::new(AtomicBool::new(false));
    let body = source(64 * MIB).cancel_with(cancel.clone());
    let sent = body.sent();
    let flag = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        flag.store(true, Ordering::Release);
    });
    let started = Instant::now();
    let e = c.send_upload(put(&url, body)).await.err().expect("cancelled");
    assert!(matches!(e, voltget_core::Error::Cancelled), "{e}");
    assert!(started.elapsed() < Duration::from_secs(2), "stopped at the cancel: {:?}", started.elapsed());
    let at_cancel = sent.load(Ordering::Relaxed);
    assert!(at_cancel < 64 * MIB as u64, "the body did not go out whole");
    eventually("the cancelled connection is closed", Duration::from_secs(5), || c.open_connections().load(Ordering::Relaxed) == 0).await;
    assert_eq!(sent.load(Ordering::Relaxed), at_cancel, "nothing more of the body went out after the cancel");
}

/// An origin that refuses at once, without reading the body, and keeps the
/// connection open: the refusal is the answer, and the rest of the body is
/// never sent once it has been read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_before_the_whole_body_is_kept_and_the_rest_is_not_sent() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicU64::new(0));
    let seen = accepted.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            seen.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                let mut head = [0u8; 4096];
                let _ = s.read(&mut head).await;
                let _ = s.write_all(b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 9\r\n\r\ntoo large").await;
                tokio::time::sleep(Duration::from_secs(3600)).await;
                drop(s);
            });
        }
    });
    let url = format!("http://{addr}/up");
    let c = client(Duration::from_secs(60));
    let body = source(64 * MIB);
    let sent = body.sent();
    let r = c.send_upload(put(&url, body)).await.expect("the refusal is an answer");
    assert_eq!(r.response.status(), 413);
    use http_body_util::BodyExt;
    let text = r.response.into_body().collect().await.expect("the refusal's own body is read").to_bytes();
    assert_eq!(&text[..], b"too large");
    drop(r.busy);
    eventually("the refused connection is closed", Duration::from_secs(5), || c.open_connections().load(Ordering::Relaxed) == 0).await;
    let after = sent.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sent.load(Ordering::Relaxed), after, "nothing more of the body went out");
    // That connection is not reused: the next request opens its own.
    let _ = c.send_upload(put(&url, source(1024))).await;
    assert_eq!(c.connections_opened(), 2);
    assert_eq!(accepted.load(Ordering::Relaxed), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn windows_sign_in_is_refused_for_an_upload_before_anything_is_sent() {
    let c = client(Duration::from_secs(5));
    let mut req = put("http://127.0.0.1:9/up", source(1024));
    req.extensions_mut().insert(voltget_core::net::context::ConnectionAuth { identity: voltget_core::net::sspi::Identity::CurrentUser });
    let e = c.send_upload(req).await.err().expect("refused");
    assert!(e.to_string().contains("Windows sign-in"), "{e}");
    assert_eq!(c.connections_opened(), 0, "refused before connecting");
}

use voltget_testserver::{Behaviour, TestOrigin};

/// A file of `len` known bytes on disk, removed when dropped.
struct TempFile(std::path::PathBuf, bytes::Bytes);
impl TempFile {
    fn new(tag: &str, len: usize) -> Self {
        let path = std::env::temp_dir().join(format!("voltget-upload-{tag}-{}.bin", std::process::id()));
        let data = Behaviour::pseudo_random(len);
        std::fs::write(&path, &data).unwrap();
        Self(path, data)
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn sha256_hex(b: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(b))
}

fn sink() -> Behaviour {
    Behaviour::serving(bytes::Bytes::new())
}

/// The bytes a file part sends are exactly the part: its length declared,
/// never chunked, and the origin's own hash of what arrived agrees.
async fn exact_part(c: &InterfaceClient, origin: &TestOrigin, file: &TempFile, version: voltget_core::net::HttpVersion) {
    let (offset, len) = (1_000_003u64, 9 * MIB as u64);
    let body = UploadBody::from_file(&file.0, offset, len).await.unwrap();
    let r = c.send_upload(put(&origin.url("/up/part"), body)).await.expect("uploaded");
    assert_eq!(r.response.status(), 201);
    assert_eq!(r.version, version);
    let part = &file.1[offset as usize..(offset + len) as usize];
    let etag = r.response.headers()["etag"].to_str().unwrap().to_string();
    assert_eq!(etag, format!("\"{}\"", sha256_hex(part)));
    drop(r);
    let u = origin.stats().uploads().pop().expect("recorded");
    assert_eq!((u.declared_len, u.received), (Some(len), len), "{u:?}");
    assert!(u.complete && !u.chunked, "a length known up front, so no chunked encoding: {u:?}");
    assert_eq!(u.sha256, sha256_hex(part));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_part_arrives_exact_with_its_length_declared_over_http1() {
    let origin = TestOrigin::start(sink()).await.unwrap();
    let file = TempFile::new("h1", 12 * MIB);
    exact_part(&client(Duration::from_secs(30)), &origin, &file, voltget_core::net::HttpVersion::Http1).await;
}

#[cfg(feature = "test-trust-roots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_part_arrives_exact_over_tls_and_http2() {
    let (origin, ca) = TestOrigin::start_tls(sink()).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    let file = TempFile::new("h2", 12 * MIB);
    exact_part(&client(Duration::from_secs(30)), &origin, &file, voltget_core::net::HttpVersion::Http2).await;
}

/// The body is read as the link takes it: with the origin reading at
/// 1 MiB/s, a 48 MiB upload has read only what the link carried plus the
/// buffers between, never the file. Memory is bounded by the transfer, not
/// the file's size.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_is_read_no_faster_than_the_link_takes_it() {
    let mut b = sink();
    b.upload_capacity_by_source = vec![("127.0.0.1".parse().unwrap(), MIB as u64)];
    let origin = TestOrigin::start(b).await.unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let body = source(48 * MIB).cancel_with(cancel.clone());
    let sent = body.sent();
    let c = client(Duration::from_secs(30));
    let url = origin.url("/up/slow");
    let task = tokio::spawn(async move { c.send_upload(put(&url, body)).await.err() });
    tokio::time::sleep(Duration::from_secs(3)).await;
    let read = sent.load(Ordering::Relaxed);
    let arrived = origin.stats().upload_bytes_by_source().values().sum::<u64>();
    println!("after 3 s: {read} read from the source, {arrived} arrived");
    assert!(arrived <= 4 * MIB as u64, "the link is 1 MiB/s: {arrived}");
    assert!(read <= arrived + 16 * MIB as u64, "read ahead of the link only by the buffers between: {read} vs {arrived}");
    cancel.store(true, Ordering::Release);
    assert!(matches!(task.await.unwrap(), Some(voltget_core::Error::Cancelled)));
}

/// A warm connection from an ordinary request carries an upload, and a
/// connection that sent its whole body and was answered is reused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_use_warm_connections_and_leave_them_reusable() {
    let mut b = sink();
    b.body = bytes::Bytes::from_static(b"hello");
    let origin = TestOrigin::start(b).await.unwrap();
    let c = client(Duration::from_secs(30));
    let get = http::Request::get(origin.file_url()).body(http_body_util::Full::new(bytes::Bytes::new())).unwrap();
    let r = c.send(get).await.unwrap();
    use http_body_util::BodyExt;
    let _ = r.response.into_body().collect().await.unwrap();
    drop(r.busy);
    for n in 2..=3u64 {
        let r = c.send_upload(put(&origin.url("/up/w"), source(256 * 1024))).await.unwrap();
        assert_eq!(r.response.status(), 201);
        assert_eq!(r.request_on_connection, n, "the warm connection carried it");
        let _ = r.response.into_body().collect().await;
        drop(r.busy);
    }
    assert_eq!(c.connections_opened(), 1);
}

/// Each adapter's client sends on its own address: the origin sees each
/// upload from the source address of the adapter it was sent on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_goes_out_on_the_adapter_it_was_sent_on() {
    if std::net::TcpListener::bind("127.0.0.2:0").is_err() {
        eprintln!("127.0.0.2 is not available here; skipped");
        return;
    }
    let origin = TestOrigin::start(sink()).await.unwrap();
    let a = client_on(adapter(9411, "127.0.0.1"), Duration::from_secs(30));
    let b = client_on(adapter(9412, "127.0.0.2"), Duration::from_secs(30));
    for (c, n) in [(&a, 1000usize), (&b, 3000)] {
        let r = c.send_upload(put(&origin.url("/up/l"), source(n))).await.unwrap();
        assert_eq!(r.response.status(), 201);
        assert!(r.proof.is_honoured(), "bound as asked: {:?}", r.proof.actual_local);
        assert_eq!(r.proof.actual_local.ip(), c.interface().ipv4[0]);
    }
    let by = origin.stats().upload_bytes_by_source();
    assert_eq!(by.get(&"127.0.0.1".parse().unwrap()), Some(&1000));
    assert_eq!(by.get(&"127.0.0.2".parse().unwrap()), Some(&3000));
}
