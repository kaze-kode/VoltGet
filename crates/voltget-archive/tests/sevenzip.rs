// SPDX-License-Identifier: AGPL-3.0-only
//! The 7-Zip adapter against real 7-Zip.
//!
//! These tests need 7-Zip on the machine. When there is none they print
//! "skipped" and pass, because a missing tool is not a broken adapter — the
//! unit tests in `src/sevenzip.rs` cover the parsing and the error mapping
//! from captured output and run everywhere. A run that must prove the real
//! integration sets `VOLTGET_REQUIRE_SEVENZIP=1`, and then a missing 7-Zip
//! fails every test here instead of passing them unexercised. What is here is the part no captured output can
//! prove: that the switches are right, that a hostile archive really does
//! behave the way the safety module says it does, and that what lands on disk
//! is what went in.
//!
//! Fixtures are built two ways. The plain ones are written byte by byte by
//! `voltget_archive::testing`, so they are exact and include archives no tool
//! would make. The ones that need a compressor or a password are made by
//! running 7-Zip's own `a` command, which VoltGet itself never does.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use voltget_archive::testing::{payload, tree_of, Item, TempDir};
use voltget_archive::{
    detect, safety, ArchiveEngine, ArchiveError, ArchiveFormat, ArchiveTask, ConflictPolicy, ExtractionProgress,
    ExtractionRequest,
};
use voltget_archive::limits::Limits;
use voltget_archive::sevenzip::SevenZip;

/// The adapter, or `None` with a printed reason.
async fn engine(scratch: &Path) -> Option<SevenZip> {
    let seven = SevenZip::discover(scratch.join("scratch")).await;
    let availability = seven.availability().await.expect("availability never fails");
    if availability.present() {
        return Some(seven);
    }
    let why = availability.problem.unwrap_or_else(|| "no 7-Zip".into());
    // Not a pass by default where the real thing is required.
    if std::env::var_os("VOLTGET_REQUIRE_SEVENZIP").is_some() {
        panic!("VOLTGET_REQUIRE_SEVENZIP is set, and 7-Zip is not usable: {why}");
    }
    eprintln!("skipped: {why}");
    None
}

/// Where 7-Zip is, for building fixtures only.
async fn builder(scratch: &Path) -> Option<PathBuf> {
    let seven = SevenZip::discover(scratch.join("scratch")).await;
    seven.availability().await.ok().and_then(|a| a.path).map(PathBuf::from)
}

/// Whether this 7-Zip lists RAR among the formats it reads (`7zz i`).
async fn reads_rar(seven: &SevenZip) -> bool {
    let exe = seven.availability().await.ok().and_then(|a| a.path).expect("a 7-Zip to ask");
    let out = tokio::process::Command::new(exe).arg("i").output().await.expect("7-Zip runs");
    String::from_utf8_lossy(&out.stdout).lines().any(|l| l.split_whitespace().any(|w| w == "Rar" || w == "Rar5"))
}

/// Run 7-Zip to *make* an archive. Only tests do this.
async fn make(seven: &Path, args: &[&str]) {
    let out = tokio::process::Command::new(seven)
        .args(args.iter().map(OsString::from))
        .output()
        .await
        .expect("7-Zip runs");
    assert!(
        out.status.success(),
        "building the fixture failed: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

fn task(format: ArchiveFormat, volumes: Vec<PathBuf>, stem: &str) -> ArchiveTask {
    ArchiveTask { format, volumes, stem: stem.into() }
}

fn silent() -> impl Fn(ExtractionProgress) + Send + Sync {
    |_| {}
}

async fn extract_into(seven: &SevenZip, t: &ArchiveTask, destination: &Path, password: Option<&str>) -> Result<(), ArchiveError> {
    std::fs::create_dir_all(destination).unwrap();
    seven
        .extract(
            ExtractionRequest {
                task: t,
                destination,
                password,
                conflict: ConflictPolicy::Rename,
                cancel: Arc::new(AtomicBool::new(false)),
                limits: Limits::default(),
            },
            &silent(),
        )
        .await
        .map(|_| ())
}

#[tokio::test]
async fn an_absent_engine_is_reported_rather_than_spawned() {
    // The one test here that does not need 7-Zip, because it is about not
    // having it. A machine without one must still start, still say why, and
    // still fail every call as itself rather than as an OS spawn error.
    let dir = TempDir::new("absent");
    let nowhere = dir.join("no-such-folder").join("7z.exe");
    let seven = SevenZip::at(&nowhere, dir.join("scratch")).await;

    let availability = seven.availability().await.expect("asking never fails");
    assert!(!availability.present());
    assert!(availability.path.is_none(), "nothing is claimed to be there");
    let problem = availability.problem.expect("a reason to show the user");
    assert!(!problem.is_empty());
    assert!(!problem.contains("os error"), "a written sentence, not a raw error: {problem}");

    // Both calls answer, at once, with the same thing. Nothing was spawned
    // and nothing waited on a process that was never going to exist.
    let t = task(ArchiveFormat::Zip, vec![dir.join("whatever.zip")], "whatever");
    assert_eq!(seven.inspect(&t, None).await, Err(ArchiveError::Unavailable));
    assert_eq!(extract_into(&seven, &t, &dir.join("out"), None).await, Err(ArchiveError::Unavailable));
}

#[tokio::test]
async fn an_ordinary_zip_is_listed_and_extracted_exactly() {
    let dir = TempDir::new("plain");
    let Some(seven) = engine(&dir.0).await else { return };

    let big = payload(300_000, 7);
    let bytes = voltget_archive::testing::zip(&[
        Item::file("a.txt", b"hello world"),
        Item::file("sub/b.bin", &big),
        Item::file("مجلد عربي/ملف.txt", "عربي".as_bytes()),
    ]);
    let archive = dir.join("Season 1.zip");
    std::fs::write(&archive, &bytes).unwrap();

    let t = task(ArchiveFormat::Zip, vec![archive], "Season 1");
    let info = seven.inspect(&t, None).await.expect("listed");
    assert_eq!(info.file_count(), 3);
    assert_eq!(info.total_bytes(), 11 + big.len() as u64 + "عربي".len() as u64);
    assert!(!info.encrypted());
    safety::vet(&info).expect("nothing hostile here");

    // A destination with a space and Arabic in it: no shell, so no quoting.
    let out = dir.join("دليل الإخراج");
    extract_into(&seven, &t, &out, None).await.expect("extracted");
    let tree = tree_of(&out);
    assert_eq!(tree.get("a.txt").map(Vec::as_slice), Some(b"hello world".as_slice()));
    assert_eq!(tree.get("sub/b.bin"), Some(&big));
    assert_eq!(tree.get("مجلد عربي/ملف.txt").map(Vec::as_slice), Some("عربي".as_bytes()));
    safety::verify_contained(&out).expect("everything landed inside");
}

#[tokio::test]
async fn a_hostile_zip_is_refused_before_anything_runs() {
    let dir = TempDir::new("hostile");
    let Some(seven) = engine(&dir.0).await else { return };

    // Exactly the entries 7-Zip rewrites instead of refusing.
    let bytes = voltget_archive::testing::zip(&[
        Item::file("ok.txt", b"fine"),
        Item::file("../../escaped.txt", b"pwned"),
        Item::file("..\\..\\escaped_win.txt", b"pwned"),
        Item::file("C:/Windows/Temp/abs.txt", b"pwned"),
        Item::file("/etc/passwd", b"pwned"),
        Item::file("evil\u{202e}gpj.exe", b"bidi"),
    ]);
    let archive = dir.join("evil.zip");
    std::fs::write(&archive, &bytes).unwrap();

    let t = task(ArchiveFormat::Zip, vec![archive], "evil");
    let info = seven.inspect(&t, None).await.expect("a hostile archive still lists");
    let refusal = safety::vet(&info).expect_err("must be refused");
    assert!(matches!(refusal, ArchiveError::UnsafeEntry(_)), "got {refusal:?}");

    // And nothing was written: the refusal happens before extraction.
    assert!(!dir.join("escaped.txt").exists());
    assert!(!dir.join("ok.txt").exists());
}

#[tokio::test]
async fn a_tar_holding_a_symlink_is_refused_and_no_link_is_ever_created() {
    let dir = TempDir::new("links");
    let Some(seven) = engine(&dir.0).await else { return };

    let bytes = voltget_archive::testing::tar(&[
        Item::file("real.txt", b"real content"),
        Item::link("escape", "../../../Windows"),
        Item::link("abslink", "C:/Windows/System32"),
    ]);
    let archive = dir.join("links.tar");
    std::fs::write(&archive, &bytes).unwrap();

    let t = task(ArchiveFormat::Tar, vec![archive], "links");
    let info = seven.inspect(&t, None).await.expect("listed");
    assert_eq!(info.entries.iter().filter(|e| e.is_link).count(), 2, "both links are seen");
    assert!(matches!(safety::vet(&info), Err(ArchiveError::UnsafeEntry(_))));

    // The second half of the defence: even run anyway, `-snl-` means the
    // link is not created. Without it 7-Zip really does write a live reparse
    // point here, which is why the switch is not optional.
    let out = dir.join("out");
    extract_into(&seven, &t, &out, None).await.expect("extracted without the links");
    safety::verify_contained(&out).expect("nothing links out");
    assert!(out.join("real.txt").is_file());
    assert!(!out.join("abslink").exists(), "no link was created");
}

#[tokio::test]
async fn a_tar_holding_a_hard_link_is_refused_and_no_second_name_is_created() {
    let dir = TempDir::new("hardlinks");
    let Some(seven) = engine(&dir.0).await else { return };

    // Unlike a symlink there is no `-snh-` that works, so if this archive
    // were let through 7-Zip would give `copy.txt` a second name over
    // `real.txt`'s bytes, and `escape.txt` one over a file outside the tree.
    let bytes = voltget_archive::testing::tar(&[
        Item::file("real.txt", b"real content"),
        Item::hard_link("copy.txt", "real.txt"),
        Item::hard_link("escape.txt", "../../../Windows/win.ini"),
    ]);
    let archive = dir.join("hard.tar");
    std::fs::write(&archive, &bytes).unwrap();

    let t = task(ArchiveFormat::Tar, vec![archive], "hard");
    let info = seven.inspect(&t, None).await.expect("listed");
    assert_eq!(info.entries.iter().filter(|e| e.is_link).count(), 2, "both hard links are seen");
    assert!(matches!(safety::vet(&info), Err(ArchiveError::UnsafeEntry(_))), "the archive is refused whole");

    // And if the refusal were not there, this is what would have happened:
    // the engine writes the second name, and the after-the-fact walk is the
    // thing that notices. Both halves are exercised, not just the first.
    let out = dir.join("out");
    let tame = voltget_archive::testing::tar(&[
        Item::file("real.txt", b"real content"),
        Item::hard_link("copy.txt", "real.txt"),
    ]);
    let tame_path = dir.join("tame.tar");
    std::fs::write(&tame_path, &tame).unwrap();
    let t2 = task(ArchiveFormat::Tar, vec![tame_path], "tame");
    extract_into(&seven, &t2, &out, None).await.expect("7-Zip is happy to write it");
    assert!(out.join("copy.txt").is_file(), "7-Zip does create the hard link");
    assert_eq!(
        safety::verify_contained(&out),
        Err(ArchiveError::UnsafeEntry("it contains a link rather than a file".into())),
        "and the walk refuses what the engine wrote"
    );
}

/// Where the committed fixtures live. See `tests/fixtures/README.md` for how
/// they were made and why they are not built by 7-Zip.
fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join(name)
}

/// Copy a fixture into the scratch folder, so extraction never writes next to
/// something the repository tracks.
fn staged(dir: &TempDir, names: &[&str]) -> Vec<PathBuf> {
    names
        .iter()
        .map(|n| {
            let to = dir.join(n);
            std::fs::copy(fixture(n), &to).unwrap_or_else(|e| panic!("fixture {n} is missing: {e}"));
            to
        })
        .collect()
}

/// What every fixture holds, regenerated rather than stored: the generator
/// wrote `(i * 37 + 11) & 0xFF`, so a mismatch is a real difference and not a
/// stale expectation.
fn fixture_tree() -> std::collections::BTreeMap<String, Vec<u8>> {
    let payload: Vec<u8> = (0..4096u32).map(|i| ((i * 37 + 11) & 0xFF) as u8).collect();
    [
        ("readme.txt".to_string(), b"VoltGet archive fixture\n".to_vec()),
        ("data/payload.bin".to_string(), payload),
        ("مجلد/ملف.txt".to_string(), "عربي".as_bytes().to_vec()),
    ]
    .into_iter()
    .collect()
}

#[tokio::test]
async fn bzip2_and_xz_are_detected_inspected_and_extracted() {
    // These two were routed but never exercised end to end. The fixtures are
    // Python's libbz2 and liblzma, not 7-Zip, so what is tested is that
    // VoltGet reads another tool's output.
    for (name, format) in [("sample.tar.bz2", ArchiveFormat::Bzip2), ("sample.tar.xz", ArchiveFormat::Xz)] {
        let dir = TempDir::new("stream");
        let Some(seven) = engine(&dir.0).await else { return };
        let paths = staged(&dir, &[name]);

        // Detection, by signature rather than by the name it arrived under.
        assert_eq!(detect::sniff(&paths[0]), Some(format), "{name} is recognised by its header");
        let tasks = detect::group(&paths);
        assert_eq!(tasks.len(), 1, "{name} is one task");
        assert_eq!(tasks[0].format, format);

        // Inspection sees the compressed stream, not its contents: a
        // single-stream format holds one member, and that member is the tar.
        let info = seven.inspect(&tasks[0], None).await.unwrap_or_else(|e| panic!("{name} listed: {e:?}"));
        assert_eq!(info.entries.len(), 1, "{name} holds one stream");
        assert!(safety::vet(&info).is_ok());

        // And extraction runs both passes, so what lands is the files.
        let out = dir.join("out");
        extract_into(&seven, &tasks[0], &out, None).await.unwrap_or_else(|e| panic!("{name} extracted: {e:?}"));
        safety::verify_contained(&out).expect("contained");
        assert_eq!(tree_of(&out), fixture_tree(), "{name} came out byte for byte");
        assert!(!out.join("sample.tar").exists(), "{name} left no intermediate behind");
    }
}

#[tokio::test]
async fn a_rar_and_a_multi_volume_rar_set_come_out_as_their_files() {
    // 7-Zip reads RAR but will not write one, so these were made by WinRAR.
    let dir = TempDir::new("rar");
    let Some(seven) = engine(&dir.0).await else { return };

    let single = staged(&dir, &["sample.rar"]);
    let tasks = detect::group(&single);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].format, ArchiveFormat::Rar);
    // Debian and Ubuntu build their `7zip` without RAR (it is the separate
    // `7zip-rar`). Such a 7-Zip must refuse the file and write nothing; the
    // rest of this test needs one that reads RAR.
    if cfg!(target_os = "linux") && !reads_rar(&seven).await {
        assert_eq!(seven.inspect(&tasks[0], None).await.unwrap_err(), ArchiveError::NotAnArchive);
        eprintln!("SKIPPED the extraction: the installed 7-Zip has no RAR support");
        return;
    }
    let info = seven.inspect(&tasks[0], None).await.expect("listed");
    assert_eq!(info.file_count(), 3, "three files, the folders not counted");
    assert!(safety::vet(&info).is_ok());
    let out = dir.join("out-single");
    extract_into(&seven, &tasks[0], &out, None).await.expect("extracted");
    safety::verify_contained(&out).expect("contained");
    assert_eq!(tree_of(&out), fixture_tree());

    // The set: three files on disk, one extraction, and the volume list in
    // order. This is the shape a torrent full of `.partN.rar` arrives in.
    let parts = staged(&dir, &["multi.part1.rar", "multi.part2.rar", "multi.part3.rar"]);
    let mut shuffled = vec![parts[2].clone(), parts[0].clone(), parts[1].clone()];
    shuffled.dedup();
    let tasks = detect::group(&shuffled);
    assert_eq!(tasks.len(), 1, "three parts are one task, however they arrive");
    assert_eq!(tasks[0].volumes, parts, "and the volumes are in order");
    assert_eq!(tasks[0].compressed_bytes(), parts.iter().map(|p| p.metadata().unwrap().len()).sum::<u64>());

    let info = seven.inspect(&tasks[0], None).await.expect("listed");
    assert_eq!(info.volumes, Some(3), "7-Zip agrees there are three");
    assert_eq!(info.missing_volume, None);
    let out = dir.join("out-multi");
    extract_into(&seven, &tasks[0], &out, None).await.expect("extracted");
    safety::verify_contained(&out).expect("contained");
    assert_eq!(tree_of(&out), fixture_tree(), "the set came out byte for byte");
}

#[tokio::test]
async fn a_damaged_archive_and_a_file_that_is_not_one_are_told_apart() {
    let dir = TempDir::new("broken");
    let Some(seven) = engine(&dir.0).await else { return };

    let good = voltget_archive::testing::zip(&[Item::file("a.bin", &payload(200_000, 3))]);
    let mut damaged = good.clone();
    damaged[120..140].copy_from_slice(b"XXXXXXXXXXXXXXXXXXXX");
    let corrupt = dir.join("corrupt.zip");
    std::fs::write(&corrupt, &damaged).unwrap();
    let t = task(ArchiveFormat::Zip, vec![corrupt], "corrupt");
    let out = dir.join("out-corrupt");
    assert_eq!(extract_into(&seven, &t, &out, None).await, Err(ArchiveError::Corrupt));

    let truncated = dir.join("truncated.zip");
    std::fs::write(&truncated, &good[..500]).unwrap();
    let t = task(ArchiveFormat::Zip, vec![truncated], "truncated");
    let e = seven.inspect(&t, None).await.unwrap_err();
    assert!(matches!(e, ArchiveError::Corrupt | ArchiveError::NotAnArchive), "got {e:?}");

    let text = dir.join("notanarchive.zip");
    std::fs::write(&text, b"just text, not an archive at all").unwrap();
    assert_eq!(detect::sniff(&text), None, "detection alone already says no");
    let t = task(ArchiveFormat::Zip, vec![text], "notanarchive");
    assert_eq!(seven.inspect(&t, None).await.unwrap_err(), ArchiveError::NotAnArchive);
}

#[tokio::test]
async fn a_password_is_asked_for_checked_and_accepted() {
    let dir = TempDir::new("password");
    let Some(seven) = engine(&dir.0).await else { return };
    let Some(builder) = builder(&dir.0).await else { return };

    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src").join("secret.txt"), b"classified").unwrap();
    let plain_header = dir.join("locked.7z");
    make(
        &builder,
        &["a", "-t7z", "-psecret", plain_header.to_str().unwrap(), dir.join("src").join("*").to_str().unwrap()],
    )
    .await;
    let t = task(ArchiveFormat::SevenZip, vec![plain_header.clone()], "locked");

    // The listing works — the headers are not encrypted — and says so.
    let info = seven.inspect(&t, None).await.expect("listed");
    assert!(info.encrypted(), "the listing already knows a password is needed");
    assert!(!info.header_encrypted);

    let out = dir.join("out-none");
    assert_eq!(extract_into(&seven, &t, &out, None).await, Err(ArchiveError::PasswordRequired));
    let out = dir.join("out-wrong");
    assert_eq!(
        extract_into(&seven, &t, &out, Some("not-it")).await,
        Err(ArchiveError::WrongPassword),
        "a wrong password is not corruption"
    );
    let out = dir.join("out-right");
    extract_into(&seven, &t, &out, Some("secret")).await.expect("extracted");
    assert_eq!(std::fs::read(out.join("secret.txt")).unwrap(), b"classified");

    // Encrypted headers: even the listing needs the password.
    let hidden = dir.join("hidden.7z");
    make(
        &builder,
        &["a", "-t7z", "-psecret", "-mhe=on", hidden.to_str().unwrap(), dir.join("src").join("*").to_str().unwrap()],
    )
    .await;
    let t = task(ArchiveFormat::SevenZip, vec![hidden], "hidden");
    assert_eq!(seven.inspect(&t, None).await.unwrap_err(), ArchiveError::PasswordRequired);
    let info = seven.inspect(&t, Some("secret")).await.expect("listed with the password");
    assert_eq!(info.file_count(), 1);

    // A password is read by 7-Zip from its stdin, never from its command
    // line; a non-ASCII one arrives intact.
    let unicode = "كلمة-Pässwörd";
    let intl = dir.join("intl.7z");
    let with_password = format!("-p{unicode}");
    make(
        &builder,
        &["a", "-t7z", &with_password, "-mhe=on", intl.to_str().unwrap(), dir.join("src").join("*").to_str().unwrap()],
    )
    .await;
    let t = task(ArchiveFormat::SevenZip, vec![intl], "intl");
    assert_eq!(seven.inspect(&t, Some("Pässwörd")).await.unwrap_err(), ArchiveError::WrongPassword);
    let out = dir.join("out-intl");
    extract_into(&seven, &t, &out, Some(unicode)).await.expect("extracted with a non-ASCII password");
    assert_eq!(std::fs::read(out.join("secret.txt")).unwrap(), b"classified");
}

#[tokio::test]
async fn a_multi_volume_set_is_one_extraction_and_a_gap_is_reported() {
    let dir = TempDir::new("volumes");
    let Some(seven) = engine(&dir.0).await else { return };
    let Some(builder) = builder(&dir.0).await else { return };

    std::fs::create_dir_all(dir.join("src")).unwrap();
    let body = payload(250_000, 11);
    std::fs::write(dir.join("src").join("big.bin"), &body).unwrap();
    let archive = dir.join("Game.7z");
    make(
        &builder,
        &["a", "-t7z", "-v100k", archive.to_str().unwrap(), dir.join("src").join("*").to_str().unwrap()],
    )
    .await;

    // Detection turns the parts into exactly one task.
    let parts: Vec<PathBuf> = (1..=3).map(|n| dir.join(&format!("Game.7z.00{n}"))).collect();
    assert!(parts.iter().all(|p| p.is_file()), "three volumes were written");
    let tasks = detect::group(&parts);
    assert_eq!(tasks.len(), 1, "one logical archive, not three");
    assert_eq!(tasks[0].volumes.len(), 3);
    assert_eq!(tasks[0].stem, "Game");
    assert!(tasks[0].multipart());

    let out = dir.join("out");
    extract_into(&seven, &tasks[0], &out, None).await.expect("extracted");
    assert_eq!(std::fs::read(out.join("big.bin")).unwrap(), body);

    // A set with a hole in it is refused by name, before an engine is asked.
    let gapped = TempDir::new("gapped");
    let mut kept = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        if i == 1 {
            continue;
        }
        let to = gapped.join(p.file_name().unwrap().to_str().unwrap());
        std::fs::copy(p, &to).unwrap();
        kept.push(to);
    }
    let t = &detect::group(&kept)[0];
    let e = seven.inspect(t, None).await.unwrap_err();
    assert!(
        matches!(e, ArchiveError::MissingVolume(_) | ArchiveError::Corrupt | ArchiveError::NotAnArchive),
        "an incomplete set must not extract: {e:?}"
    );
}

#[tokio::test]
async fn a_compressed_tar_comes_out_as_its_files_in_one_task() {
    let dir = TempDir::new("targz");
    let Some(seven) = engine(&dir.0).await else { return };
    let Some(builder) = builder(&dir.0).await else { return };

    let inner = voltget_archive::testing::tar(&[
        Item::file("Release/notes.txt", b"read me"),
        Item::file("Release/data.bin", &payload(90_000, 5)),
    ]);
    let tar_path = dir.join("Bundle.tar");
    std::fs::write(&tar_path, &inner).unwrap();
    let gz = dir.join("Bundle.tar.gz");
    make(&builder, &["a", "-tgzip", gz.to_str().unwrap(), tar_path.to_str().unwrap()]).await;
    std::fs::remove_file(&tar_path).unwrap();

    assert!(matches!(
        detect::classify(&gz),
        detect::Role::Archive { format: ArchiveFormat::Gzip, .. }
    ));
    let t = task(ArchiveFormat::Gzip, vec![gz], "Bundle");
    let out = dir.join("out");
    extract_into(&seven, &t, &out, None).await.expect("extracted");

    let tree = tree_of(&out);
    assert_eq!(tree.get("Release/notes.txt").map(Vec::as_slice), Some(b"read me".as_slice()));
    assert!(tree.contains_key("Release/data.bin"));
    assert!(!out.join("Bundle.tar").exists(), "the intermediate tar does not survive");
}

async fn extract_limited(seven: &SevenZip, t: &ArchiveTask, destination: &Path, limits: Limits) -> Result<(), ArchiveError> {
    std::fs::create_dir_all(destination).unwrap();
    seven
        .extract(
            ExtractionRequest { task: t, destination, password: None, conflict: ConflictPolicy::Rename, cancel: Arc::new(AtomicBool::new(false)), limits },
            &silent(),
        )
        .await
        .map(|_| ())
}

/// A compressed tar's inner tar is vetted and checked against the limits like
/// any archive before its second pass (O-ARC-D3): a name that reads as
/// something else is refused, and so is a tar with more entries than the
/// limits allow, though the outer listing showed one member.
#[tokio::test]
async fn a_compressed_tar_is_held_to_the_same_rules_as_a_plain_one() {
    let dir = TempDir::new("targz-rules");
    let Some(seven) = engine(&dir.0).await else { return };
    let Some(builder) = builder(&dir.0).await else { return };
    let gz_of = |name: &str, items: &[Item]| {
        let tar_path = dir.join(&format!("{name}.tar"));
        std::fs::write(&tar_path, voltget_archive::testing::tar(items)).unwrap();
        (tar_path, dir.join(&format!("{name}.tar.gz")))
    };

    // A deceptive name inside: refused, and nothing of the tar lands.
    let (tar_path, gz) = gz_of("Disguised", &[Item::file("Release/report\u{202E}fdp.exe", b"MZ")]);
    make(&builder, &["a", "-tgzip", gz.to_str().unwrap(), tar_path.to_str().unwrap()]).await;
    std::fs::remove_file(&tar_path).unwrap();
    let out = dir.join("out-disguised");
    let e = extract_limited(&seven, &task(ArchiveFormat::Gzip, vec![gz], "Disguised"), &out, Limits::default()).await.expect_err("a deceptive name extracted");
    assert!(matches!(e, ArchiveError::UnsafeEntry(_)), "{e:?}");
    assert!(!tree_of(&out).keys().any(|k| k.contains("report")), "the disguised file landed: {:?}", tree_of(&out).keys().collect::<Vec<_>>());

    // More entries than allowed inside one member.
    let (tar_path, gz) = gz_of("Many", &[Item::file("a.txt", b"a"), Item::file("b.txt", b"b"), Item::file("c.txt", b"c")]);
    make(&builder, &["a", "-tgzip", gz.to_str().unwrap(), tar_path.to_str().unwrap()]).await;
    std::fs::remove_file(&tar_path).unwrap();
    let few = Limits { max_entries: 2, ..Limits::default() };
    let e = extract_limited(&seven, &task(ArchiveFormat::Gzip, vec![gz], "Many"), &dir.join("out-many"), few).await.expect_err("past the entry limit");
    assert!(matches!(e, ArchiveError::TooManyEntries { found: 3, limit: 2 }), "{e:?}");
}

/// What a single-stream member really expands to is held to the limits,
/// whatever its header said (O-ARC-D3: a gzip's ISIZE is the archive's own
/// claim; bzip2 has none).
#[tokio::test]
async fn a_single_stream_member_is_held_to_the_limits_by_what_it_writes() {
    let dir = TempDir::new("gz-bytes");
    let Some(seven) = engine(&dir.0).await else { return };
    let Some(builder) = builder(&dir.0).await else { return };
    let plain = dir.join("zeros.bin");
    std::fs::write(&plain, vec![0u8; 4 * 1024 * 1024]).unwrap();
    let bz = dir.join("zeros.bin.bz2");
    make(&builder, &["a", "-tbzip2", bz.to_str().unwrap(), plain.to_str().unwrap()]).await;
    std::fs::remove_file(&plain).unwrap();
    let small = Limits { max_bytes: 1024 * 1024, ..Limits::default() };
    let e = extract_limited(&seven, &task(ArchiveFormat::Bzip2, vec![bz], "zeros.bin"), &dir.join("out"), small).await.expect_err("past the byte limit");
    assert!(matches!(e, ArchiveError::TooLarge { limit: 1_048_576, .. }), "{e:?}");
}

const MIB: u64 = 1024 * 1024;

/// How far [`hides_its_size`] expands.
const HIDDEN: u64 = 2048 * MIB;

/// A `.bz2` of under 10 KB that expands to [`HIDDEN`] bytes of zeros. bzip2
/// does not say so, so no listing refuses it.
async fn hides_its_size(dir: &TempDir, builder: &Path) -> ArchiveTask {
    let (plain, one, bz) = (dir.join("zeros.bin"), dir.join("one.bz2"), dir.join("zeros.bin.bz2"));
    std::fs::write(&plain, vec![0u8; 64 * MIB as usize]).unwrap();
    make(builder, &["a", "-tbzip2", one.to_str().unwrap(), plain.to_str().unwrap()]).await;
    std::fs::remove_file(&plain).unwrap();
    // Streams one after the other are one bzip2 file.
    std::fs::write(&bz, std::fs::read(&one).unwrap().repeat((HIDDEN / (64 * MIB)) as usize)).unwrap();
    let t = task(ArchiveFormat::Bzip2, vec![bz], "zeros.bin");
    assert!(t.compressed_bytes() < 10_000, "{}", t.compressed_bytes());
    t
}

/// Why `t` was stopped, which has to be before all of it was on the disk.
async fn stopped_early(seven: &SevenZip, t: &ArchiveTask, out: &Path, limits: Limits) -> ArchiveError {
    let e = extract_limited(seven, t, out, limits).await.expect_err("all of it was extracted");
    let wrote: u64 = std::fs::read_dir(out).unwrap().flatten().map(|f| std::fs::metadata(f.path()).unwrap().len()).sum();
    assert!(wrote < HIDDEN, "{e:?}, but only once all of its {wrote} bytes were on the disk");
    // As the Core does with the folder: 7-Zip has ended and holds nothing.
    std::fs::remove_dir_all(out).expect("what was written can be removed at once");
    e
}

/// A-11: an archive that does not say what it expands to is stopped while it
/// is being written, by each limit, and not once the disk holds all of it.
#[tokio::test]
async fn an_archive_that_hides_its_size_is_stopped_while_it_is_written() {
    let dir = TempDir::new("hides-size");
    let Some(seven) = engine(&dir.0).await else { return };
    let Some(builder) = builder(&dir.0).await else { return };
    let t = hides_its_size(&dir, &builder).await;
    let info = seven.inspect(&t, None).await.expect("listed");
    assert_eq!(info.total_bytes(), 0, "its listing gives no size");

    let e = stopped_early(&seven, &t, &dir.join("out-bytes"), Limits { max_bytes: 64 * MIB, ..Limits::default() }).await;
    assert!(matches!(e, ArchiveError::TooLarge { expands_to, limit } if limit == 64 * MIB && expands_to > limit), "{e:?}");

    let e = stopped_early(&seven, &t, &dir.join("out-ratio"), Limits { ratio_floor: 1, ..Limits::default() }).await;
    assert!(matches!(e, ArchiveError::Suspicious { ratio } if ratio > 1000), "{e:?}");

    // The room that is there now, less 256 MiB, has to stay free.
    let free = voltget_core::disk::free_space(&dir.0).expect("the free space is known");
    let e = stopped_early(&seven, &t, &dir.join("out-room"), Limits { space_margin: free.saturating_sub(256 * MIB), ..Limits::default() }).await;
    assert!(matches!(e, ArchiveError::NotEnoughSpace { needed, free } if needed > free), "{e:?}");
}

/// The other side of A-11: a `.tar.gz` is written twice over, the tar and
/// then what is in it. That is not twice the expansion.
#[tokio::test]
async fn a_compressed_tars_own_tar_is_not_counted_in_its_ratio() {
    let dir = TempDir::new("targz-ratio");
    let Some(seven) = engine(&dir.0).await else { return };
    let Some(builder) = builder(&dir.0).await else { return };
    let tar_path = dir.join("Zeros.tar");
    let zeros = vec![0u8; 4 * MIB as usize];
    std::fs::write(&tar_path, voltget_archive::testing::tar(&[Item::file("Release/zeros.bin", &zeros)])).unwrap();
    let gz = dir.join("Zeros.tar.gz");
    make(&builder, &["a", "-tgzip", gz.to_str().unwrap(), tar_path.to_str().unwrap()]).await;
    let once = std::fs::metadata(&tar_path).unwrap().len() / std::fs::metadata(&gz).unwrap().len();
    std::fs::remove_file(&tar_path).unwrap();
    let limits = Limits { ratio_floor: 1, max_ratio: once * 3 / 2, ..Limits::default() };
    let out = dir.join("out");
    extract_limited(&seven, &task(ArchiveFormat::Gzip, vec![gz], "Zeros"), &out, limits).await.expect("within its ratio");
    assert_eq!(std::fs::metadata(out.join("Release/zeros.bin")).unwrap().len(), 4 * MIB);
}

#[tokio::test]
async fn progress_climbs_to_the_end_and_a_cancel_stops_the_process() {
    let dir = TempDir::new("progress");
    let Some(seven) = engine(&dir.0).await else { return };
    let Some(builder) = builder(&dir.0).await else { return };

    // Compressible enough to be big on the way out, small enough to keep.
    std::fs::create_dir_all(dir.join("src")).unwrap();
    for i in 0..3 {
        std::fs::write(dir.join("src").join(format!("z{i}.bin")), vec![0u8; 120_000_000]).unwrap();
    }
    let archive = dir.join("Slow.7z");
    make(
        &builder,
        &["a", "-t7z", "-mx3", archive.to_str().unwrap(), dir.join("src").join("*").to_str().unwrap()],
    )
    .await;
    std::fs::remove_dir_all(dir.join("src")).unwrap();
    let t = task(ArchiveFormat::SevenZip, vec![archive], "Slow");

    let run = |cancel_at_once: bool| {
        let t = &t;
        let seven = &seven;
        let dir = &dir;
        async move {
            let seen: Arc<Mutex<Vec<u16>>> = Arc::default();
            let cancel = Arc::new(AtomicBool::new(false));
            let watcher = seen.clone();
            let stopper = cancel.clone();
            let on_progress = move |p: ExtractionProgress| {
                watcher.lock().unwrap().push(p.permille);
                // At the first reading, which 7-Zip writes as `0%` before it
                // has done any of the work: the whole extraction is still
                // ahead, so there is no race about whether it notices.
                if cancel_at_once {
                    stopper.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            };
            let out = dir.join(if cancel_at_once { "out-cancelled" } else { "out" });
            std::fs::create_dir_all(&out).unwrap();
            let result = seven
                .extract(
                    ExtractionRequest {
                        task: t,
                        destination: &out,
                        password: None,
                        conflict: ConflictPolicy::Rename,
                        cancel,
                        limits: Limits::default(),
                    },
                    &on_progress,
                )
                .await;
            let seen = seen.lock().unwrap().clone();
            (result, seen, out)
        }
    };

    let (result, seen, out) = run(false).await;
    result.expect("extracted");
    assert!(seen.len() > 1, "progress was reported more than once: {seen:?}");
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "progress never goes backwards: {seen:?}");
    assert_eq!(seen.last(), Some(&1000), "it ends at the end: {seen:?}");
    assert_eq!(tree_of(&out).len(), 3);

    let (result, _, out) = run(true).await;
    assert_eq!(result.map(|_| ()), Err(ArchiveError::Cancelled));
    // Cancelling touches only the folder being written into; the archive
    // itself is untouched, and so is everything the download produced.
    assert!(t.first().is_file(), "cancelling does not delete the archive");
    // Nothing reached anywhere but the folder it was given.
    safety::verify_contained(&out).expect("nothing escaped");
    // How far it got before stopping is 7-Zip's timing, not a contract, and
    // asserting on it would be asserting on this machine's disk speed.
    // Interrupting an extraction *mid-flight* is tested deterministically
    // against a scripted engine in `voltget-app-api`.
}

#[tokio::test]
async fn an_existing_file_is_not_silently_replaced() {
    let dir = TempDir::new("conflict");
    let Some(seven) = engine(&dir.0).await else { return };

    let bytes = voltget_archive::testing::zip(&[Item::file("a.txt", b"from the archive")]);
    let archive = dir.join("c.zip");
    std::fs::write(&archive, &bytes).unwrap();
    let t = task(ArchiveFormat::Zip, vec![archive], "c");

    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("a.txt"), b"the user's own file").unwrap();

    extract_into(&seven, &t, &out, None).await.expect("extracted");
    assert_eq!(
        std::fs::read(out.join("a.txt")).unwrap(),
        b"the user's own file",
        "Rename keeps what was there"
    );
    assert_eq!(std::fs::read(out.join("a_1.txt")).unwrap(), b"from the archive");
}

// ── N-AUT-01: many entries, and archives that lie about their size ─────────

/// A stored ZIP whose entries each claim `claimed` bytes uncompressed, in the
/// local headers and the central directory, as a bomb's listing does.
fn claiming(mut zip: Vec<u8>, claimed: u32) -> Vec<u8> {
    let u16_at = |z: &[u8], i: usize| u16::from_le_bytes([z[i], z[i + 1]]) as usize;
    let u32_at = |z: &[u8], i: usize| u32::from_le_bytes(z[i..i + 4].try_into().unwrap()) as usize;
    let eocd = zip.len() - 22;
    let (count, mut central) = (u16_at(&zip, eocd + 10), u32_at(&zip, eocd + 16));
    for _ in 0..count {
        let local = u32_at(&zip, central + 42);
        zip[local + 22..local + 26].copy_from_slice(&claimed.to_le_bytes());
        zip[central + 24..central + 28].copy_from_slice(&claimed.to_le_bytes());
        central += 46 + u16_at(&zip, central + 28) + u16_at(&zip, central + 30) + u16_at(&zip, central + 32);
    }
    zip
}

/// `VOLTGET_ARCHIVE_ENTRIES` (10,000) files in one ZIP: listed, inside every
/// limit, extracted, and every one lands with its own bytes.
#[tokio::test]
#[ignore = "N-AUT-01: 10,000 entries (VOLTGET_ARCHIVE_ENTRIES)"]
async fn ten_thousand_entries_are_listed_and_extracted_exactly() {
    let n: usize = std::env::var("VOLTGET_ARCHIVE_ENTRIES").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000);
    let dir = TempDir::new("many");
    let Some(seven) = engine(&dir.0).await else { return };
    let bodies: Vec<(String, Vec<u8>)> = (0..n).map(|i| (format!("set/{:03}/f{i}.txt", i / 1000), format!("entry {i}").into_bytes())).collect();
    let items: Vec<Item> = bodies.iter().map(|(p, b)| Item::file(p, b)).collect();
    let archive = dir.join("many.zip");
    std::fs::write(&archive, voltget_archive::testing::zip(&items)).unwrap();
    let t = task(ArchiveFormat::Zip, vec![archive], "many");

    let started = std::time::Instant::now();
    let info = seven.inspect(&t, None).await.expect("listed");
    let listed = started.elapsed();
    assert_eq!(info.file_count(), n);
    safety::vet(&info).expect("nothing hostile");
    voltget_archive::limits::Limits::default().check(&t, &info, None).expect("inside every limit");
    let out = dir.join("out");
    extract_into(&seven, &t, &out, None).await.expect("extracted");
    let tree = tree_of(&out);
    assert_eq!(tree.len(), n, "every entry, once");
    for (p, b) in &bodies {
        assert_eq!(tree.get(p), Some(b), "{p}");
    }
    safety::verify_contained(&out).expect("everything landed inside");
    eprintln!("N-AUT-01: {n} entries listed in {listed:?}, listed and extracted in {:?}", started.elapsed());
}

/// What a bomb's listing claims is refused by the limits before anything is
/// written: the expansion ratio (one 1.5 MiB entry claiming 4 GiB), and the
/// total (18 one-byte entries claiming 3.75 GiB each, 67.5 GiB in all).
#[tokio::test]
async fn an_archive_claiming_too_much_is_refused_from_its_listing() {
    let dir = TempDir::new("claims");
    let Some(seven) = engine(&dir.0).await else { return };
    let limits = voltget_archive::limits::Limits::default();

    let body = payload(1536 * 1024, 3);
    let bomb = dir.join("ratio.zip");
    std::fs::write(&bomb, claiming(voltget_archive::testing::zip(&[Item::file("big.bin", &body)]), 0xFFFF_0000)).unwrap();
    let t = task(ArchiveFormat::Zip, vec![bomb], "ratio");
    let info = seven.inspect(&t, None).await.expect("a bomb still lists");
    assert_eq!(info.total_bytes(), 0xFFFF_0000, "the listing reports the claim");
    assert!(matches!(limits.check(&t, &info, None), Err(ArchiveError::Suspicious { ratio }) if ratio > 1000), "{:?}", limits.check(&t, &info, None));

    let items: Vec<Item> = (0..18).map(|i| Item::file(&format!("part{i}.bin"), b"x")).collect();
    let huge = dir.join("total.zip");
    std::fs::write(&huge, claiming(voltget_archive::testing::zip(&items), 0xF000_0000)).unwrap();
    let t = task(ArchiveFormat::Zip, vec![huge], "total");
    let info = seven.inspect(&t, None).await.expect("listed");
    assert!(matches!(limits.check(&t, &info, None), Err(ArchiveError::TooLarge { expands_to, .. }) if expands_to == 18 * 0xF000_0000), "{:?}", limits.check(&t, &info, None));
    assert!(!dir.join("big.bin").exists() && !dir.join("part0.bin").exists(), "nothing was written");
}

/// A file-count bomb: 200,001 empty entries, one over the limit. Refused,
/// whichever way the listing ends, without extracting anything.
#[tokio::test]
#[ignore = "N-AUT-01: a 200,001-entry listing, about a minute"]
async fn a_file_count_bomb_is_refused_before_anything_is_written() {
    let dir = TempDir::new("countbomb");
    let Some(seven) = engine(&dir.0).await else { return };
    let items: Vec<Item> = (0..200_001).map(|i| Item::file(&format!("{i}"), b"")).collect();
    let archive = dir.join("count.zip");
    std::fs::write(&archive, voltget_archive::testing::zip(&items)).unwrap();
    let t = task(ArchiveFormat::Zip, vec![archive], "count");
    let started = std::time::Instant::now();
    let listed = seven.inspect(&t, None).await;
    let verdict = listed.as_ref().map_err(Clone::clone).and_then(|info| voltget_archive::limits::Limits::default().check(&t, info, None));
    eprintln!("N-AUT-01: count bomb listed in {:?}: {:?}", started.elapsed(), verdict.as_ref().map(|_| ()));
    assert!(matches!(verdict, Err(ArchiveError::TooManyEntries { found: 200_001, .. })), "{verdict:?}");
}
