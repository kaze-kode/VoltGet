// SPDX-License-Identifier: AGPL-3.0-only
//! What the Android app's device tests download (apps/android/app/src/androidTest): served on the development
//! machine's loopback, which the emulator reaches as 10.0.2.2 and a phone through `adb reverse`.
//!
//!   cargo run -p voltget-testserver --example android_origin
//!
//! Port 47406 is a web page: a download link, a video file and an HLS stream for the in-app browser. Its page `/more`
//! has what else a browser meets: a stream whose picture and sound come apart, a pop-up, a file the page makes itself,
//! a file to choose, and a page behind a sign-in window (`ann`, `secret`).
//!
//! Serves until killed. Development only.

use voltget_testserver::{Behaviour, TestOrigin};

const MIB: usize = 1024 * 1024;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let mut keep = Vec::new();
    // Name, size, speed for each connection (0: as fast as it goes), ranges, port.
    for (name, size, bps, ranges, port) in [
        ("fast.bin", 8 * MIB, 0, true, 47401),
        // Slow enough that a pause comes in the middle on a busy emulator too: at 384 KiB/s the file was sometimes
        // whole before the test could pause it, or see it go on.
        ("slow.bin", 24 * MIB, 48 * 1024, true, 47402),
        ("no-ranges.bin", 2 * MIB, 0, false, 47403),
        ("large.bin", 256 * MIB, 0, true, 47404),
        // Long enough to be paused, or to have the app die under it, however many connections it gets.
        ("long.bin", 64 * MIB, 64 * 1024, true, 47407),
        // `slow.bin` again under another address: what a link that ran out is replaced with.
        ("slow.bin", 24 * MIB, 0, true, 47408),
    ] {
        let mut b = Behaviour::serving(Behaviour::pseudo_random(size));
        b.throttle_bps = (bps > 0).then_some(bps as u64);
        b.content_disposition = Some(format!("attachment; filename=\"{name}\""));
        b.support_ranges = ranges;
        keep.push(TestOrigin::start_on(format!("127.0.0.1:{port}").parse().expect("an address"), b).await?);
        println!("{name} {port}");
    }
    let mut missing = Behaviour::serving(Vec::new());
    missing.force_status = Some(404);
    keep.push(TestOrigin::start_on("127.0.0.1:47405".parse().expect("an address"), missing).await?);
    tokio::spawn(page(tokio::net::TcpListener::bind("127.0.0.1:47406").await?));
    println!("ready");
    std::future::pending::<()>().await;
    Ok(())
}

/// A page that plays a file and a stream, and what they are made of. One answer for each connection, whole.
async fn page(listener: tokio::net::TcpListener) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const PAGE: &str = "<!doctype html><meta name=viewport content='width=device-width'><title>Test page</title><h1>Test page</h1>\
        <p><a href='/report.zip'>Download report.zip</a><p><video src='/clip.mp4' preload=auto></video>\
        <script>document.cookie='session=abc';fetch('/live/master.m3u8')</script>";
    const MORE: &str = "<!doctype html><meta name=viewport content='width=device-width'><title>More</title><h1>More</h1>\
        <p><a href='/popup' target=_blank>Open another page</a>\
        <p><a id=made download='notes.txt'>Save notes</a>\
        <p><a id=window target=_blank>Save invoice</a>\
        <p><input type=file>\
        <p><a href='/private'>Members</a>\
        <p id=cookie></p>\
        <script>document.getElementById('made').href=URL.createObjectURL(new Blob(['made by the page'],{type:'text/plain'}));\
        document.getElementById('window').href=URL.createObjectURL(new Blob(['an invoice'],{type:'application/octet-stream'}));\
        document.getElementById('cookie').textContent='cookie: '+(document.cookie||'none');fetch('/apart/master.m3u8')</script>";
    const APART: &str = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"sound.m3u8\"\n\
        #EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=320x240,CODECS=\"avc1.4d400d,mp4a.40.2\",AUDIO=\"a\"\npicture.m3u8\n";
    const ONE: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4,\nNAME.ts\n#EXT-X-ENDLIST\n";
    const PICTURE: &[u8] = include_bytes!("../../../apps/android/app/src/androidTest/assets/media/picture.ts");
    const SOUND: &[u8] = include_bytes!("../../../apps/android/app/src/androidTest/assets/media/sound.ts");
    const MASTER: &str = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"\n360.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\"\n720.m3u8\n";
    const MEDIA: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n\
        #EXTINF:4,\n0.ts\n#EXTINF:4,\n1.ts\n#EXTINF:4,\n2.ts\n#EXT-X-ENDLIST\n";
    // Transport stream packets: the sync byte, the null packet's address, filler.
    let piece: Vec<u8> = std::iter::repeat_with(|| [&[0x47, 0x1f, 0xff, 0x10][..], &[0xff; 184][..]].concat()).take(4000).flatten().collect();
    let piece = std::sync::Arc::new(piece);
    while let Ok((mut socket, _)) = listener.accept().await {
        let piece = piece.clone();
        tokio::spawn(async move {
            let (mut head, mut buf) = (Vec::new(), [0u8; 2048]);
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match socket.read(&mut buf).await {
                    Ok(n) if n > 0 && head.len() < 64 * 1024 => head.extend_from_slice(&buf[..n]),
                    _ => return,
                }
            }
            let head = String::from_utf8_lossy(&head);
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let signed_in = head.contains("session=abc");
            let (status, kind, extra, body): (&str, &str, &str, Vec<u8>) = match path.as_str() {
                "/" => ("200 OK", "text/html; charset=utf-8", "", PAGE.into()),
                "/more" => ("200 OK", "text/html; charset=utf-8", "", MORE.into()),
                "/popup" => ("200 OK", "text/html; charset=utf-8", "", "<!doctype html><title>Pop-up</title><h1>The other page</h1>".into()),
                // "ann:secret"
                "/private" if head.contains("Basic YW5uOnNlY3JldA==") => ("200 OK", "text/html; charset=utf-8", "", "<!doctype html><title>Members</title><h1>Welcome</h1>".into()),
                "/private" => ("401 Unauthorized", "text/html", "WWW-Authenticate: Basic realm=\"Members\"\r\n", "<h1>Members only</h1>".into()),
                "/apart/master.m3u8" => ("200 OK", "application/vnd.apple.mpegurl", "", APART.into()),
                "/apart/picture.m3u8" => ("200 OK", "application/vnd.apple.mpegurl", "", ONE.replace("NAME", "picture").into()),
                "/apart/sound.m3u8" => ("200 OK", "application/vnd.apple.mpegurl", "", ONE.replace("NAME", "sound").into()),
                "/apart/picture.ts" => ("200 OK", "video/mp2t", "", PICTURE.to_vec()),
                "/apart/sound.ts" => ("200 OK", "video/mp2t", "", SOUND.to_vec()),
                "/live/master.m3u8" => ("200 OK", "application/vnd.apple.mpegurl", "", MASTER.into()),
                "/live/360.m3u8" | "/live/720.m3u8" => ("200 OK", "application/vnd.apple.mpegurl", "", MEDIA.into()),
                "/live/0.ts" | "/live/1.ts" | "/live/2.ts" => ("200 OK", "video/mp2t", "", piece.to_vec()),
                // Only with the page's cookie: what a browser's own download has and a bare link has not.
                "/report.zip" if signed_in => ("200 OK", "application/zip", "Content-Disposition: attachment; filename=\"report.zip\"\r\n", Behaviour::pseudo_random(MIB).to_vec()),
                "/report.zip" => ("403 Forbidden", "text/plain", "", b"sign in first".to_vec()),
                "/clip.mp4" => ("200 OK", "video/mp4", "", Behaviour::pseudo_random(MIB).to_vec()),
                _ => ("404 Not Found", "text/plain", "", b"nothing here".to_vec()),
            };
            let headers = format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n", body.len());
            let _ = socket.write_all(headers.as_bytes()).await;
            if !head.starts_with("HEAD") {
                let _ = socket.write_all(&body).await;
            }
            let _ = socket.shutdown().await;
        });
    }
}
