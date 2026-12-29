// SPDX-License-Identifier: AGPL-3.0-only
//! The File Explorer's WebDAV against the in-memory Nextcloud and generic
//! WebDAV fakes (`testing`): browsing, the changes a person makes, and the
//! answers a hostile or limited server gives. Fakes model the protocol; they
//! are not the servers (real-server qualification is separate).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use voltget_cloud::explore::{self, ErrorCode, Remote, ServerKind};
use voltget_cloud::testing::{self, FakeCloud};
use voltget_cloud::{Conflict, Credentials, Export, LocalIdentity, Progress, Target, UploadSession};

fn nc() -> Target {
    Target::Nextcloud { server: testing::NC_SERVER.into(), folder: "VoltGet".into(), private_network: false }
}

fn dav() -> Target {
    Target::WebDav { endpoint: testing::DAV_ENDPOINT.into(), folder: String::new(), private_network: false }
}

fn p(segs: &[&str]) -> Vec<String> {
    segs.iter().map(|s| s.to_string()).collect()
}

const NC: &str = "nc.fake/remote.php/dav/files/ana/";
const DV: &str = "dav.fake/dav/";

fn seed(fake: &FakeCloud, base: &str) {
    fake.with_ext(|e| {
        for d in ["Photos/", "Photos/2026 – été/", "Docs/", "Empty/"] {
            e.dav_dirs.insert(format!("{base}{d}"));
        }
        e.dav_files.insert(format!("{base}Docs/Résumé.pdf"), vec![1; 300]);
        e.dav_files.insert(format!("{base}Docs/notes.txt"), b"hello".to_vec());
        e.dav_files.insert(format!("{base}Photos/2026 – été/日本 🎉.jpg"), vec![7; 1000]);
        e.dav_files.insert(format!("{base}top.bin"), vec![0; 42]);
    });
}

async fn open<'a>(fake: &'a FakeCloud, target: &Target, creds: Credentials) -> Remote<'a> {
    Remote::open(fake, target, creds).await.unwrap().0
}

#[tokio::test]
async fn nextcloud_lists_folders_with_metadata_and_learns_the_user_id_once() {
    let fake = FakeCloud::new();
    seed(&fake, NC);
    fake.with_ext(|e| {
        e.dav_checksums.insert(format!("{NC}Docs/notes.txt"), "SHA1:aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d MD5:5d41402abc4b2a76b9719d911017c592".into());
    });
    let (remote, renewed) = Remote::open(&fake, &nc(), fake.nextcloud_creds()).await.unwrap();
    let Some(Credentials::WebDav { user_id, .. }) = renewed else { panic!("the user id is learned and handed back to be sealed") };
    assert_eq!(user_id.as_deref(), Some(testing::NC_USER_ID));
    assert_eq!(remote.kind(), ServerKind::Nextcloud);

    let root = remote.list(&[]).await.unwrap();
    assert!(root.folder.folder && root.folder.path.is_empty());
    let names: Vec<&str> = root.items.iter().map(|i| i.name.as_str()).collect();
    for want in ["Photos", "Docs", "Empty", "top.bin"] {
        assert!(names.contains(&want), "{want} in {names:?}");
    }
    assert_eq!(root.hidden, 0);
    let top = root.items.iter().find(|i| i.name == "top.bin").unwrap();
    assert_eq!((top.size, top.folder, top.path.clone()), (Some(42), false, p(&["top.bin"])));
    assert!(top.modified_unix.is_some_and(|t| t > 1_700_000_000), "getlastmodified read as Unix seconds");
    assert!(top.permissions.known && top.permissions.delete && top.permissions.rename);
    let docs = root.items.iter().find(|i| i.name == "Docs").unwrap();
    assert_eq!(docs.size, Some(305), "a Nextcloud folder's size is its tree's");

    let docs = remote.list(&p(&["Docs"])).await.unwrap();
    let notes = docs.items.iter().find(|i| i.name == "notes.txt").unwrap();
    assert_eq!(notes.content_type.as_deref(), Some("text/plain"));
    assert_eq!(notes.checksums.md5.as_deref(), Some("5d41402abc4b2a76b9719d911017c592"));
    assert!(docs.items.iter().any(|i| i.name == "Résumé.pdf"));

    let deep = remote.list(&p(&["Photos", "2026 – été"])).await.unwrap();
    assert_eq!(deep.items.len(), 1);
    assert_eq!(deep.items[0].path, p(&["Photos", "2026 – été", "日本 🎉.jpg"]), "Unicode and emoji kept exactly");
    assert!(remote.list(&p(&["Empty"])).await.unwrap().items.is_empty());

    let gone = remote.list(&p(&["Nope"])).await.unwrap_err();
    assert_eq!(gone.code, ErrorCode::NotFound);
    let file = remote.list(&p(&["top.bin"])).await.unwrap_err();
    assert_eq!(file.code, ErrorCode::NotFound, "a file is not listed as a folder");
}

#[tokio::test]
async fn a_hostile_listing_cannot_show_or_reach_anything_outside_the_folder() {
    let fake = FakeCloud::new();
    seed(&fake, DV);
    fake.with_ext(|e| e.dav_hostile = true);
    let remote = open(&fake, &dav(), fake.webdav_creds()).await;
    let docs = remote.list(&p(&["Docs"])).await.unwrap();
    let names: Vec<&str> = docs.items.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.iter().all(|n| ["Résumé.pdf", "notes.txt"].contains(n)), "{names:?}");
    assert_eq!(docs.hidden, 5, "a climb out, another folder, an encoded slash, a deeper path, another host's path");
    for item in &docs.items {
        assert_eq!(item.path[..1], p(&["Docs"])[..], "every item is in the folder asked for");
    }
}

#[tokio::test]
async fn generic_webdav_reads_rfc_3744_privileges_and_a_read_only_folder_refuses_changes() {
    let fake = FakeCloud::new();
    seed(&fake, DV);
    fake.with_ext(|e| {
        e.dav_read_only.insert(format!("{DV}Docs/"));
    });
    let remote = open(&fake, &dav(), fake.webdav_creds()).await;
    assert_eq!(remote.kind(), ServerKind::WebDav);
    let root = remote.list(&[]).await.unwrap();
    let docs = root.items.iter().find(|i| i.name == "Docs").unwrap();
    assert!(docs.permissions.known && !docs.permissions.add_files, "read only");
    let listing = remote.list(&p(&["Docs"])).await.unwrap();
    let notes = listing.items.iter().find(|i| i.name == "notes.txt").unwrap();
    assert!(!notes.permissions.delete && !notes.permissions.write);

    assert_eq!(remote.mkdir(&p(&["Docs"]), "New").await.unwrap_err().code, ErrorCode::Forbidden);
    assert_eq!(remote.delete(&p(&["Docs", "notes.txt"]), false).await.unwrap_err().code, ErrorCode::Forbidden);
    assert_eq!(remote.rename(&p(&["Docs", "notes.txt"]), false, "n.txt").await.unwrap_err().code, ErrorCode::Forbidden);
    assert!(fake.dav_file(&format!("{DV}Docs/notes.txt")).is_some(), "nothing changed");
}

#[tokio::test]
async fn folders_are_made_once_and_a_taken_name_is_never_replaced() {
    let fake = FakeCloud::new();
    seed(&fake, NC);
    let remote = open(&fake, &nc(), fake.nextcloud_creds()).await;
    assert_eq!(remote.mkdir(&p(&["Docs"]), "Ünïcode ✓").await.unwrap(), p(&["Docs", "Ünïcode ✓"]));
    assert!(remote.list(&p(&["Docs", "Ünïcode ✓"])).await.unwrap().items.is_empty());
    assert_eq!(remote.mkdir(&p(&["Docs"]), "Ünïcode ✓").await.unwrap_err().code, ErrorCode::AlreadyExists);
    assert_eq!(remote.mkdir(&[], "top.bin").await.unwrap_err().code, ErrorCode::AlreadyExists, "a file's name");
    assert_eq!(remote.mkdir(&p(&["Gone"]), "x").await.unwrap_err().code, ErrorCode::ParentMissing);
    for bad in ["", "..", "a/b", "a\\b", "x\u{7}"] {
        assert_eq!(remote.mkdir(&[], bad).await.unwrap_err().code, ErrorCode::InvalidName, "{bad:?}");
    }
    assert_eq!(remote.list(&p(&["..", "etc"])).await.unwrap_err().code, ErrorCode::InvalidName, "no path climbs out");
}

#[tokio::test]
async fn rename_and_move_never_overwrite_and_a_folder_moves_with_everything_in_it() {
    let fake = FakeCloud::new();
    seed(&fake, NC);
    let remote = open(&fake, &nc(), fake.nextcloud_creds()).await;
    // Rename a file; the same name is nothing to do.
    assert_eq!(remote.rename(&p(&["Docs", "notes.txt"]), false, "Notes – 2026.txt").await.unwrap(), p(&["Docs", "Notes – 2026.txt"]));
    assert!(fake.dav_file(&format!("{NC}Docs/Notes – 2026.txt")).is_some());
    assert_eq!(remote.rename(&p(&["Docs", "Notes – 2026.txt"]), false, "Notes – 2026.txt").await.unwrap(), p(&["Docs", "Notes – 2026.txt"]));
    // A taken name: refused, both kept.
    let taken = remote.rename(&p(&["Docs", "Notes – 2026.txt"]), false, "Résumé.pdf").await.unwrap_err();
    assert_eq!(taken.code, ErrorCode::AlreadyExists);
    assert_eq!(fake.dav_file(&format!("{NC}Docs/Résumé.pdf")).unwrap(), vec![1; 300], "never replaced");
    // Move a folder into another, with what it holds.
    assert_eq!(remote.move_into(&p(&["Photos"]), true, &p(&["Docs"])).await.unwrap(), p(&["Docs", "Photos"]));
    assert!(fake.dav_file(&format!("{NC}Docs/Photos/2026 – été/日本 🎉.jpg")).is_some());
    assert!(remote.list(&p(&["Photos"])).await.is_err());
    // Into itself or below itself: refused before anything is sent.
    assert_eq!(remote.move_into(&p(&["Docs"]), true, &p(&["Docs", "Photos"])).await.unwrap_err().code, ErrorCode::Forbidden);
    // Where it already is: nothing to do.
    assert_eq!(remote.move_into(&p(&["Docs", "Résumé.pdf"]), false, &p(&["Docs"])).await.unwrap(), p(&["Docs", "Résumé.pdf"]));
    // Onto a taken name elsewhere.
    fake.with_ext(|e| {
        e.dav_files.insert(format!("{NC}Empty/Résumé.pdf"), vec![9]);
    });
    assert_eq!(remote.move_into(&p(&["Docs", "Résumé.pdf"]), false, &p(&["Empty"])).await.unwrap_err().code, ErrorCode::AlreadyExists);
    assert_eq!(fake.dav_file(&format!("{NC}Empty/Résumé.pdf")).unwrap(), vec![9]);
    // Gone in the meantime.
    assert_eq!(remote.rename(&p(&["Docs", "vanished.txt"]), false, "x.txt").await.unwrap_err().code, ErrorCode::NotFound);
    // The root cannot be renamed or moved.
    assert_eq!(remote.rename(&[], true, "x").await.unwrap_err().code, ErrorCode::Forbidden);
}

#[tokio::test]
async fn a_lock_is_reported_and_a_partial_folder_delete_names_what_stayed() {
    let fake = FakeCloud::new();
    seed(&fake, NC);
    fake.with_ext(|e| {
        e.dav_files.insert(format!("{NC}Docs/locked.odt"), vec![5; 10]);
        e.dav_locked.insert(format!("{NC}Docs/locked.odt"));
    });
    let remote = open(&fake, &nc(), fake.nextcloud_creds()).await;
    assert_eq!(remote.rename(&p(&["Docs", "locked.odt"]), false, "x.odt").await.unwrap_err().code, ErrorCode::Locked);
    assert_eq!(remote.delete(&p(&["Docs", "locked.odt"]), false).await.unwrap_err().code, ErrorCode::Locked);
    let d = remote.delete(&p(&["Docs"]), true).await.unwrap();
    assert!(!d.removed, "the folder stays while a member could not go");
    assert_eq!(d.refused, vec![(p(&["Docs", "locked.odt"]), 423)]);
    assert!(fake.dav_file(&format!("{NC}Docs/notes.txt")).is_none(), "the rest went");
    assert!(fake.dav_file(&format!("{NC}Docs/locked.odt")).is_some());
    // A file and a whole folder.
    let d = remote.delete(&p(&["top.bin"]), false).await.unwrap();
    assert!(d.removed && !d.already_gone);
    let d = remote.delete(&p(&["top.bin"]), false).await.unwrap();
    assert!(d.removed && d.already_gone, "already gone is reported as such");
    let d = remote.delete(&p(&["Photos"]), true).await.unwrap();
    assert!(d.removed && d.refused.is_empty());
    assert!(fake.dav_file(&format!("{NC}Photos/2026 – été/日本 🎉.jpg")).is_none());
    assert_eq!(remote.delete(&[], true).await.unwrap_err().code, ErrorCode::Forbidden, "never the account's top folder");
}

#[tokio::test]
async fn nextcloud_searches_below_a_folder_and_generic_webdav_says_it_cannot() {
    let fake = FakeCloud::new();
    seed(&fake, NC);
    let remote = open(&fake, &nc(), fake.nextcloud_creds()).await;
    let hits = remote.search(&[], "RÉSUMÉ").await.unwrap();
    assert_eq!(hits.iter().map(|i| i.path.clone()).collect::<Vec<_>>(), vec![p(&["Docs", "Résumé.pdf"])]);
    let hits = remote.search(&p(&["Photos"]), "🎉").await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, p(&["Photos", "2026 – été", "日本 🎉.jpg"]));
    assert!(remote.search(&p(&["Docs"]), "日本").await.unwrap().is_empty(), "only below the folder");
    assert_eq!(remote.search(&[], "  ").await.unwrap_err().code, ErrorCode::InvalidName);
    let injected = remote.search(&[], "</d:literal></d:like><x>").await.unwrap();
    assert!(injected.is_empty(), "the literal is escaped, not markup");

    let generic = open(&fake, &dav(), fake.webdav_creds()).await;
    assert_eq!(generic.search(&[], "x").await.unwrap_err().code, ErrorCode::Unsupported);
}

#[tokio::test]
async fn capabilities_say_what_each_server_offers() {
    let fake = FakeCloud::new();
    let c = open(&fake, &nc(), fake.nextcloud_creds()).await.capabilities().await.unwrap();
    assert!(c.search && c.moves && c.resumable_uploads);
    assert_eq!(c.trash, Some(true), "Nextcloud's trash bin, from its capabilities");
    assert!(c.dav.contains(&"1".to_string()));
    let g = open(&fake, &dav(), fake.webdav_creds()).await.capabilities().await.unwrap();
    assert!(!g.search && !g.resumable_uploads && g.moves);
    assert_eq!(g.trash, None, "a generic server does not say");
}

#[tokio::test]
async fn a_revoked_password_and_a_server_error_are_told_apart() {
    let fake = FakeCloud::new();
    seed(&fake, DV);
    let remote = open(&fake, &dav(), fake.webdav_creds()).await;
    fake.fault("dav.fake/dav/Docs", 503, "");
    // A read is tried once more after a network failure, but a 503 is an
    // answer: reported as the server's trouble.
    assert_eq!(remote.list(&p(&["Docs"])).await.unwrap_err().code, ErrorCode::Offline);
    fake.with_ext(|e| e.dav_revoked = true);
    let e = remote.list(&p(&["Docs"])).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthRequired);
    assert!(!e.message.contains(testing::DAV_PASSWORD));
}

#[tokio::test]
async fn a_large_folder_lists_within_bounds_and_a_too_large_one_says_so() {
    let fake = FakeCloud::new();
    fake.with_ext(|e| {
        e.dav_dirs.insert(format!("{DV}big/"));
        for i in 0..20_000 {
            e.dav_files.insert(format!("{DV}big/file-{i:05}.bin"), Vec::new());
        }
    });
    let remote = open(&fake, &dav(), fake.webdav_creds()).await;
    let started = std::time::Instant::now();
    let l = remote.list(&p(&["big"])).await.unwrap();
    assert_eq!(l.items.len(), 20_000);
    assert!(started.elapsed() < std::time::Duration::from_secs(20), "{:?}", started.elapsed());
    fake.with_ext(|e| {
        for i in 20_000..(explore::MAX_LISTING + 5) {
            e.dav_files.insert(format!("{DV}big/file-{i:05}.bin"), Vec::new());
        }
    });
    let e = remote.list(&p(&["big"])).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::TooLarge, "{e:?}");
}

#[tokio::test]
async fn an_abort_stops_a_request_in_flight() {
    let fake = FakeCloud::new();
    seed(&fake, DV);
    fake.with_ext(|e| {
        e.delay_on = "dav.fake/dav/Docs/notes".into();
        e.delay_ms = 5_000;
    });
    let flag = Arc::new(AtomicBool::new(false));
    let remote = open(&fake, &dav(), fake.webdav_creds()).await.abort_with(flag.clone());
    let f2 = flag.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        f2.store(true, Ordering::Relaxed);
    });
    let started = std::time::Instant::now();
    let e = remote.rename(&p(&["Docs", "notes.txt"]), false, "x.txt").await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Cancelled);
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert!(fake.dav_file(&format!("{DV}Docs/notes.txt")).is_some(), "nothing was renamed");
}

#[tokio::test]
async fn the_authorization_for_a_download_is_basic_to_the_typed_origin() {
    let fake = FakeCloud::new();
    let remote = open(&fake, &dav(), fake.webdav_creds()).await;
    let auth = remote.authorization().unwrap();
    assert_eq!(auth, format!("Basic {}", testing::b64(&format!("{}:{}", testing::DAV_USER, testing::DAV_PASSWORD))));
    assert_eq!(remote.url(&p(&["a b", "c#d.txt"]), false), "https://dav.fake/dav/a%20b/c%23d.txt");
}

// ── uploads into a chosen folder (an `Export` with the explorer's options) ──

struct Quiet;
impl Progress for Quiet {
    fn phase(&self, _: voltget_cloud::Phase) {}
    fn committed(&self, _: u64, _: &UploadSession) {}
    fn credentials(&self, _: &Credentials) {}
}

struct Tmp(PathBuf);
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn local(tag: &str, bytes: &[u8]) -> Tmp {
    let p = std::env::temp_dir().join(format!("voltget-explorer-{tag}-{}.bin", std::process::id()));
    std::fs::write(&p, bytes).unwrap();
    Tmp(p)
}

fn upload(target: Target, creds: Credentials, f: &Tmp, name: &str, conflict: Conflict, overwrite: bool) -> Export {
    let identity = LocalIdentity::of(&f.0, None).unwrap();
    let mut e = Export::new(target, creds, f.0.clone(), name.into(), identity, UploadSession::None, 0, Arc::new(AtomicBool::new(false)));
    e.endpoints = testing::endpoints();
    e.conflict = conflict;
    e.overwrite = overwrite;
    e.chunk_override = Some(64 * 1024);
    e
}

#[tokio::test]
async fn replace_is_one_step_and_only_when_chosen_on_both_servers() {
    for (target, base, creds) in [(nc(), NC, FakeCloud::new().nextcloud_creds()), (dav(), DV, FakeCloud::new().webdav_creds())] {
        let fake = FakeCloud::new();
        seed(&fake, base);
        let folder = Remote::upload_target(&target, &p(&["Docs"])).unwrap();
        // Chunked on Nextcloud (larger than one chunk), whole on WebDAV.
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let f = local(&format!("replace-{}", target.provider()), &data);
        let kept = upload(folder.clone(), creds.clone(), &f, "notes.txt", Conflict::KeepBoth, false).run(&fake, &Quiet).await.unwrap();
        assert_eq!(kept.remote.name, "notes (2).txt", "keep both");
        assert_eq!(fake.dav_file(&format!("{base}Docs/notes.txt")).unwrap(), b"hello".to_vec());
        let failed = upload(folder.clone(), creds.clone(), &f, "notes.txt", Conflict::Fail, false).run(&fake, &Quiet).await.unwrap_err();
        assert_eq!(failed, voltget_cloud::CloudError::AlreadyExists, "skip");
        let replaced = upload(folder.clone(), creds.clone(), &f, "notes.txt", Conflict::KeepBoth, true).run(&fake, &Quiet).await.unwrap();
        assert_eq!(replaced.remote.name, "notes.txt");
        assert_eq!(fake.dav_file(&format!("{base}Docs/notes.txt")).unwrap(), data, "replaced as chosen");
        // An upload into a folder that is not there yet makes it (and its parents).
        let nested = Remote::upload_target(&target, &p(&["New", "Deeper ✓"])).unwrap();
        upload(nested, creds.clone(), &f, "data.bin", Conflict::KeepBoth, false).run(&fake, &Quiet).await.unwrap();
        assert_eq!(fake.dav_file(&format!("{base}New/Deeper ✓/data.bin")).unwrap(), data);
    }
}

#[tokio::test]
async fn an_upload_reports_bytes_sent_while_a_single_request_runs() {
    let fake = FakeCloud::new();
    seed(&fake, DV);
    fake.with_ext(|e| {
        e.delay_on = ".part".into();
        e.delay_ms = 400;
    });
    let f = local("sent", &vec![3u8; 100_000]);
    let mut x = upload(Remote::upload_target(&dav(), &p(&["Docs"])).unwrap(), fake.webdav_creds(), &f, "big.bin", Conflict::KeepBoth, false);
    let sent = Arc::new(std::sync::atomic::AtomicU64::new(0));
    x.sent = Some(sent.clone());
    let watch = sent.clone();
    let peak = tokio::spawn(async move {
        let mut peak = 0;
        for _ in 0..60 {
            peak = peak.max(watch.load(Ordering::Relaxed));
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        peak
    });
    x.run(&fake, &Quiet).await.unwrap();
    assert!(peak.await.unwrap() > 0, "the request's bytes were reported while it ran");
    assert_eq!(sent.load(Ordering::Relaxed), 0, "and set back once the answer was in");
}
