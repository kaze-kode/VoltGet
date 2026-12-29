// SPDX-License-Identifier: AGPL-3.0-only
//! Linux: the key that seals VoltGet's secrets is kept by the Secret Service.
//!
//! Windows seals each secret with DPAPI, whose key Windows keeps for the
//! account. Linux has no such call. Its equivalent is the desktop's Secret
//! Service (`org.freedesktop.secrets`: GNOME Keyring, KWallet, KeePassXC),
//! which keeps what it is given encrypted under the user's login. VoltGet
//! keeps one random 256-bit key there and seals every secret with it itself:
//! ChaCha20-Poly1305, a random nonce for each blob, and the purpose as
//! associated data, so a blob moved to another field does not open there
//! (LEAK-D5, as on Windows). The store files hold only ciphertext, and a
//! copied profile, a backup or another account gets nothing usable.
//!
//! The key crosses the session bus in the Secret Service's `plain` session
//! (I4, accepted): the bus is this user's own socket, and a program running
//! as this user can ask the service for the key itself, as it can call DPAPI
//! on Windows. An encrypted session (`dh-ietf1024-sha256-aes128-cbc-pkcs7`)
//! would only hide the key from a program that can already watch this user's
//! bus, which can equally ask for it; it is not used.
//!
//! What remains is the same-user limit every desktop keyring has: any program
//! of this user can read the key, or put an item with the same attributes in
//! the keyring first. When several items match, VoltGet warns and takes the
//! one it made (its own label, a readable creation time), the oldest of those,
//! so every VoltGet of this account takes the same one; the order is not
//! changed for a single item, so nothing sealed before is stranded.
//!
//! The key is held as little as possible: in memory it is wiped when dropped
//! (`Zeroizing`), and so are the hexadecimal copies made to read and store it.
//! The copy in the static stays for the process's life, since every seal
//! needs it; the bytes zbus received are in its message buffer, which is
//! dropped (not wiped) after reading.
//!
//! The service's signals are believed only from the connection that answered
//! VoltGet's own call (its unique name, from the reply's header, I3): a
//! well-known name in a match rule is not checked by zbus, and a signal sent
//! straight to VoltGet arrives whatever the bus's rules say.
//!
//! Asking for the key never holds the lock while the service, or the user at
//! its prompt, is waited for (N4): one caller asks. Every other caller waits
//! only for the service's own answer, and no longer than [`OTHERS_WAIT`] from
//! when it was asked: an unlocked keyring answers in milliseconds, and a login
//! saved or opened in that moment must not be refused for it. Once the user is
//! being prompted, or that time has passed, they are told at once that no key
//! is available yet, as when the keyring stays locked. A secret that cannot be
//! opened for that reason is kept sealed, not dropped (L4, in the store).
//!
//! **No Secret Service** (a headless machine, a bare window manager), or one
//! that stays locked: nothing is sealed, so nothing is persisted — the safe
//! failure the parent module describes. A key in a file beside the store
//! would protect nothing from whoever copies the profile, so there is none.

use super::Purpose;
use futures_util::StreamExt;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305, NONCE_LEN};
use ring::rand::{SecureRandom, SystemRandom};
use std::collections::HashMap;
use std::io;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zeroize::{Zeroize, Zeroizing};

/// Begins a blob sealed here. Windows' blobs begin `VG2\0` or with DPAPI's
/// version, so a store carried between the two systems opens on neither.
const MARK: &[u8] = b"VGL1";
const KEY_LEN: usize = 32;

const BUS: &str = "org.freedesktop.secrets";
const PATH: &str = "/org/freedesktop/secrets";
const SERVICE: &str = "org.freedesktop.Secret.Service";
const COLLECTION: &str = "org.freedesktop.Secret.Collection";
const ITEM: &str = "org.freedesktop.Secret.Item";
const PROMPT: &str = "org.freedesktop.Secret.Prompt";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// The keyring a desktop unlocks at login.
const DEFAULT_COLLECTION: &str = "/org/freedesktop/secrets/aliases/default";
/// What the key's item is found by.
const ATTRIBUTES: [(&str, &str); 2] = [("application", "com.voltget.desktop"), ("voltget-key", "secrets-v1")];
/// The label VoltGet gives the key's item.
const LABEL: &str = "VoltGet: the key for saved logins";

/// The whole exchange, with the time a user takes to unlock a keyring.
const ANSWER_WITHIN: Duration = Duration::from_secs(45);
/// After a failure the service is not asked again for this long: a locked
/// keyring would put its prompt up at every secret otherwise.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(300);

/// How long the other callers wait for the answer to the one that asks,
/// counted from when it asked: a service that hangs holds each of them up
/// once, not at every secret.
const OTHERS_WAIT: Duration = Duration::from_secs(10);

enum Key {
    NotAsked,
    /// One caller is asking the service now; the lock is not held meanwhile.
    /// `prompting`: the keyring's prompt is up, and the answer is the user's.
    Asking { since: Instant, prompting: bool },
    Have(Zeroizing<[u8; KEY_LEN]>),
    Refused(Instant),
}

static KEY: Mutex<Key> = Mutex::new(Key::NotAsked);
/// Told whenever an ask ends, or its prompt goes up.
static CHANGED: Condvar = Condvar::new();

fn lock() -> MutexGuard<'static, Key> {
    KEY.lock().unwrap_or_else(|e| e.into_inner())
}

/// The keyring's prompt is going up: nobody else waits for the user.
fn prompt_is_up() {
    if let Key::Asking { prompting, .. } = &mut *lock() {
        *prompting = true;
    }
    CHANGED.notify_all();
}

fn unavailable(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, format!("no secret protection available ({why}); not persisting"))
}

/// What a caller does next, decided under the lock.
enum Next {
    Use(Zeroizing<[u8; KEY_LEN]>),
    Fail(&'static str),
    /// Another caller is asking: look again when it has its answer, or after
    /// this long.
    Wait(Duration),
    Ask,
}

/// Decide what the caller does, and mark the key as being asked for when
/// this caller is the one to ask.
fn next_step(state: &mut Key, now: Instant) -> Next {
    match &*state {
        Key::Have(k) => return Next::Use(k.clone()),
        Key::Asking { prompting: true, .. } => return Next::Fail("the keyring is waiting to be unlocked"),
        Key::Asking { since, .. } => {
            let left = OTHERS_WAIT.saturating_sub(now.saturating_duration_since(*since));
            return if left.is_zero() { Next::Fail("the Secret Service is being asked for the key") } else { Next::Wait(left) };
        }
        Key::Refused(at) if now.saturating_duration_since(*at) < ASK_AGAIN_AFTER => return Next::Fail("the Secret Service did not give the key"),
        Key::NotAsked | Key::Refused(_) => {}
    }
    *state = Key::Asking { since: now, prompting: false };
    Next::Ask
}

/// The key, asked for once. Only one caller asks, and the lock is not held
/// while the service (or the user at its prompt, up to [`ANSWER_WITHIN`]) is
/// waited for (N4). A caller that comes meanwhile waits for the service's
/// answer, never for the user's.
fn key() -> io::Result<Zeroizing<[u8; KEY_LEN]>> {
    let mut state = lock();
    loop {
        match next_step(&mut state, Instant::now()) {
            Next::Use(k) => return Ok(k),
            Next::Fail(why) => return Err(unavailable(why)),
            Next::Wait(left) => state = CHANGED.wait_timeout(state, left).unwrap_or_else(|e| e.into_inner()).0,
            Next::Ask => break,
        }
    }
    drop(state);
    let got = fetch();
    let answer = match got {
        Ok(k) => {
            *lock() = Key::Have(k.clone());
            Ok(k)
        }
        Err(e) => {
            tracing::warn!(error = %e, "secrets are not saved: the Secret Service gave no key");
            *lock() = Key::Refused(Instant::now());
            Err(e)
        }
    };
    CHANGED.notify_all();
    answer
}

/// On a thread and runtime of its own: the callers are in the Core's
/// runtime, where a second one cannot be entered.
fn fetch() -> io::Result<Zeroizing<[u8; KEY_LEN]>> {
    std::thread::Builder::new()
        .name("voltget-secret-key".into())
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            rt.block_on(async {
                match tokio::time::timeout(ANSWER_WITHIN, from_service()).await {
                    Ok(r) => r,
                    Err(_) => Err(unavailable("the Secret Service did not answer in time")),
                }
            })
        })?
        .join()
        .map_err(|_| unavailable("the key could not be read"))?
}

fn bus(e: zbus::Error) -> io::Error {
    unavailable(&format!("Secret Service: {e}"))
}

async fn from_service() -> io::Result<Zeroizing<[u8; KEY_LEN]>> {
    let conn = zbus::Connection::session().await.map_err(bus)?;
    let reply = conn.call_method(Some(BUS), PATH, Some(SERVICE), "OpenSession", &("plain", Value::from(""))).await.map_err(bus)?;
    // The connection that answered: the service's unique name, which its
    // prompts' signals must come from (I3).
    let service = reply.header().sender().map(|s| s.as_str().to_owned()).ok_or_else(|| unavailable("the Secret Service's answer names no sender"))?;
    let (_, session): (OwnedValue, OwnedObjectPath) = reply.body().deserialize().map_err(bus)?;

    let (mut open, locked) = search(&conn).await?;
    if !locked.is_empty() {
        unlock(&conn, &service, &locked).await?;
        open = search(&conn).await?.0;
    }
    if let Some(key) = chosen(&conn, &session, &open).await {
        return Ok(key);
    }
    // The first secret on this account: make the key and give it to the
    // default keyring.
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    SystemRandom::new().fill(&mut key[..]).map_err(|_| unavailable("no random key could be made"))?;
    create(&conn, &service, &session, &key).await?;
    drop(key);
    // Another VoltGet may have made one in the same moment. Every one of
    // them takes the same one (see `pick`), so they all hold the same key.
    let open = search(&conn).await?.0;
    chosen(&conn, &session, &open).await.ok_or_else(|| unavailable("the Secret Service did not keep the key"))
}

/// The key's items: those that can be read, and those in a locked keyring.
async fn search(conn: &zbus::Connection) -> io::Result<(Vec<OwnedObjectPath>, Vec<OwnedObjectPath>)> {
    let attributes: HashMap<&str, &str> = ATTRIBUTES.into_iter().collect();
    let reply = conn.call_method(Some(BUS), PATH, Some(SERVICE), "SearchItems", &(attributes,)).await.map_err(bus)?;
    reply.body().deserialize().map_err(bus)
}

/// One keyring item that holds a key.
struct Found {
    /// Its creation time; `None` when it could not be read.
    created: Option<u64>,
    /// Whether it has the label VoltGet gives the item it makes.
    ours: bool,
    path: String,
    key: Zeroizing<[u8; KEY_LEN]>,
}

/// The key of the item `pick` chooses among `items`.
async fn chosen(conn: &zbus::Connection, session: &OwnedObjectPath, items: &[OwnedObjectPath]) -> Option<Zeroizing<[u8; KEY_LEN]>> {
    let mut found: Vec<Found> = Vec::new();
    for item in items {
        let created = match conn.call_method(Some(BUS), item.as_str(), Some(PROPERTIES), "Get", &(ITEM, "Created")).await {
            Ok(reply) => reply.body().deserialize::<OwnedValue>().ok().and_then(|v| u64::try_from(v).ok()),
            Err(_) => None,
        };
        let ours = match conn.call_method(Some(BUS), item.as_str(), Some(PROPERTIES), "Get", &(ITEM, "Label")).await {
            Ok(reply) => reply.body().deserialize::<OwnedValue>().ok().and_then(|v| String::try_from(v).ok()).is_some_and(|l| l == LABEL),
            Err(_) => false,
        };
        let Ok(reply) = conn.call_method(Some(BUS), item.as_str(), Some(ITEM), "GetSecret", &(session,)).await else { continue };
        type Secret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);
        let body = reply.body();
        let secret: Secret = match body.deserialize::<Secret>() {
            Ok(s) => s,
            Err(_) => match body.deserialize::<(Secret,)>() {
                Ok((s,)) => s,
                Err(_) => continue,
            },
        };
        let (_, _, value, _) = secret;
        let value = Zeroizing::new(value);
        if let Some(key) = key_of(&value) {
            found.push(Found { created, ours, path: item.as_str().to_owned(), key });
        }
    }
    if found.len() > 1 {
        tracing::warn!(items = found.len(), "the keyring holds more than one VoltGet key; the one VoltGet made is used");
    }
    pick(found)
}

/// Which of several matching items is the key (I4): the items VoltGet made
/// (its label, a creation time that can be read) before any other, and among
/// those the oldest, then the first by path, so every VoltGet of this account
/// takes the same one. With one item, it is that item, as before.
fn pick(mut found: Vec<Found>) -> Option<Zeroizing<[u8; KEY_LEN]>> {
    found.sort_by(|a, b| {
        let rank = |f: &Found| (!(f.ours && f.created.is_some()), f.created.unwrap_or(u64::MAX));
        rank(a).cmp(&rank(b)).then_with(|| a.path.cmp(&b.path))
    });
    found.into_iter().next().map(|f| f.key)
}

/// The key as it is kept: 64 hexadecimal digits, text a keyring's own
/// viewer shows without harm to its screen. Every copy made on the way is
/// wiped.
fn key_of(stored: &[u8]) -> Option<Zeroizing<[u8; KEY_LEN]>> {
    let text = std::str::from_utf8(stored).ok()?;
    let bytes = Zeroizing::new(hex::decode(text.trim()).ok()?);
    if bytes.len() != KEY_LEN {
        return None;
    }
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    key.copy_from_slice(&bytes);
    Some(key)
}

async fn create(conn: &zbus::Connection, service: &str, session: &OwnedObjectPath, key: &[u8; KEY_LEN]) -> io::Result<()> {
    let locked = match conn.call_method(Some(BUS), DEFAULT_COLLECTION, Some(PROPERTIES), "Get", &(COLLECTION, "Locked")).await {
        Ok(reply) => reply.body().deserialize::<OwnedValue>().ok().and_then(|v| bool::try_from(v).ok()).unwrap_or(false),
        Err(_) => return Err(unavailable("the Secret Service has no default keyring")),
    };
    if locked {
        let default = OwnedObjectPath::try_from(DEFAULT_COLLECTION).map_err(|_| unavailable("the default keyring has no path"))?;
        unlock(conn, service, &[default]).await?;
    }
    let attributes: HashMap<&str, &str> = ATTRIBUTES.into_iter().collect();
    let mut properties: HashMap<&str, Value<'_>> = HashMap::new();
    properties.insert("org.freedesktop.Secret.Item.Label", Value::from(LABEL));
    properties.insert("org.freedesktop.Secret.Item.Attributes", Value::from(attributes));
    let session_path: ObjectPath<'_> = session.as_ref();
    let secret = (session_path, Vec::<u8>::new(), hex::encode(key).into_bytes(), "text/plain");
    // Not replacing: see `from_service` on two VoltGets at once.
    let call = (properties, secret, false);
    let answered = conn.call_method(Some(BUS), DEFAULT_COLLECTION, Some(COLLECTION), "CreateItem", &call).await;
    // The key's hexadecimal copy is wiped whatever the answer.
    let (_, (_, _, mut hex_key, _), _) = call;
    hex_key.zeroize();
    let reply = answered.map_err(bus)?;
    let (_, prompt): (OwnedObjectPath, OwnedObjectPath) = reply.body().deserialize().map_err(bus)?;
    run_prompt(conn, service, prompt).await
}

async fn unlock(conn: &zbus::Connection, service: &str, objects: &[OwnedObjectPath]) -> io::Result<()> {
    let reply = conn.call_method(Some(BUS), PATH, Some(SERVICE), "Unlock", &(objects,)).await.map_err(bus)?;
    let (_, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) = reply.body().deserialize().map_err(bus)?;
    run_prompt(conn, service, prompt).await
}

/// Whether a signal comes from the service: its sender is the unique name
/// that answered VoltGet's call (I3). A signal with no sender, or another
/// one, is not the service's.
fn from_service_sender(service: &str, sender: Option<&str>) -> bool {
    !service.is_empty() && sender == Some(service)
}

/// The keyring's own prompt, when the service asks for one (`/` is none),
/// until the user answers it. Only the service's own `Completed` is believed
/// (I3): the rule names its unique name, and each signal's sender is checked
/// again here.
async fn run_prompt(conn: &zbus::Connection, service: &str, prompt: OwnedObjectPath) -> io::Result<()> {
    if prompt.as_str() == "/" {
        return Ok(());
    }
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(service)
        .and_then(|b| b.interface(PROMPT))
        .and_then(|b| b.member("Completed"))
        .and_then(|b| b.path(prompt.as_str()))
        .map_err(bus)?
        .build();
    let mut signals = zbus::MessageStream::for_match_rule(rule, conn, Some(4)).await.map_err(bus)?;
    prompt_is_up();
    conn.call_method(Some(BUS), prompt.as_str(), Some(PROMPT), "Prompt", &("",)).await.map_err(bus)?;
    while let Some(next) = signals.next().await {
        let Ok(msg) = next else { break };
        let header = msg.header();
        if !from_service_sender(service, header.sender().map(|s| s.as_str())) {
            tracing::warn!("a keyring prompt's answer came from another program; ignored");
            continue;
        }
        let (dismissed, _): (bool, OwnedValue) = msg.body().deserialize().map_err(bus)?;
        return if dismissed { Err(unavailable("the keyring was left locked")) } else { Ok(()) };
    }
    Err(unavailable("the keyring's prompt gave no answer"))
}

fn aad(purpose: Purpose) -> Vec<u8> {
    format!("voltget/{}/v2", purpose.name()).into_bytes()
}

fn seal_with_key(key: &[u8; KEY_LEN], purpose: Purpose, plaintext: &[u8]) -> io::Result<Vec<u8>> {
    let failed = |_| io::Error::other("the secret could not be sealed");
    let mut nonce = [0u8; NONCE_LEN];
    SystemRandom::new().fill(&mut nonce).map_err(failed)?;
    let cipher = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).map_err(failed)?);
    let mut body = plaintext.to_vec();
    cipher.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(aad(purpose)), &mut body).map_err(failed)?;
    let mut sealed = Vec::with_capacity(MARK.len() + NONCE_LEN + body.len());
    sealed.extend_from_slice(MARK);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&body);
    Ok(sealed)
}

fn open_with_key(key: &[u8; KEY_LEN], purpose: Purpose, sealed: &[u8]) -> io::Result<Vec<u8>> {
    let not_ours = || io::Error::new(io::ErrorKind::InvalidData, "the secret does not open");
    let rest = sealed.strip_prefix(MARK).ok_or_else(not_ours)?;
    if rest.len() < NONCE_LEN {
        return Err(not_ours());
    }
    let (nonce, body) = rest.split_at(NONCE_LEN);
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| not_ours())?;
    let cipher = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).map_err(|_| not_ours())?);
    let mut body = body.to_vec();
    let plain = cipher.open_in_place(nonce, Aad::from(aad(purpose)), &mut body).map_err(|_| not_ours())?;
    Ok(plain.to_vec())
}

pub fn seal(purpose: Purpose, plaintext: &[u8]) -> io::Result<Vec<u8>> {
    let key = key()?;
    seal_with_key(&key, purpose, plaintext)
}

pub fn open(purpose: Purpose, sealed: &[u8]) -> io::Result<Vec<u8>> {
    let key = key()?;
    open_with_key(&key, purpose, sealed)
}

/// Nothing was sealed on Linux before a purpose was part of every blob.
pub fn reseal(_purpose: Purpose, _sealed_hex: &mut String) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: [u8; KEY_LEN] = [7; KEY_LEN];

    #[test]
    fn seals_and_opens_with_the_key() {
        for p in Purpose::ALL {
            let sealed = seal_with_key(&K, p, b"sid=abc123; theme=dark").unwrap();
            assert!(sealed.starts_with(MARK));
            assert!(!sealed.windows(6).any(|w| w == b"abc123"), "ciphertext must not contain the value");
            assert_eq!(open_with_key(&K, p, &sealed).unwrap(), b"sid=abc123; theme=dark", "{p:?}");
        }
    }

    #[test]
    fn the_same_secret_never_seals_to_the_same_bytes() {
        let a = seal_with_key(&K, Purpose::JobCookie, b"sid=abc123").unwrap();
        let b = seal_with_key(&K, Purpose::JobCookie, b"sid=abc123").unwrap();
        assert_ne!(a, b, "a nonce of its own for every blob");
    }

    #[test]
    fn a_tampered_or_cut_blob_does_not_open() {
        let sealed = seal_with_key(&K, Purpose::JobCookie, b"sid=abc123").unwrap();
        for i in 0..sealed.len() {
            let mut bad = sealed.clone();
            bad[i] ^= 0x01;
            assert!(open_with_key(&K, Purpose::JobCookie, &bad).is_err(), "byte {i}");
        }
        for cut in 0..sealed.len() {
            assert!(open_with_key(&K, Purpose::JobCookie, &sealed[..cut]).is_err(), "cut to {cut}");
        }
        assert!(open_with_key(&K, Purpose::JobCookie, b"").is_err());
    }

    /// LEAK-D5, as on Windows.
    #[test]
    fn a_blob_sealed_for_one_purpose_never_opens_as_another() {
        for a in Purpose::ALL {
            let sealed = seal_with_key(&K, a, b"for one purpose only").unwrap();
            for b in Purpose::ALL.into_iter().filter(|b| *b != a) {
                assert!(open_with_key(&K, b, &sealed).is_err(), "sealed as {a:?}, opened as {b:?}");
            }
        }
    }

    #[test]
    fn another_accounts_key_opens_nothing() {
        let sealed = seal_with_key(&K, Purpose::SiteLogin, b"hunter2").unwrap();
        assert!(open_with_key(&[8; KEY_LEN], Purpose::SiteLogin, &sealed).is_err());
    }

    #[test]
    fn a_blob_from_windows_does_not_open_here() {
        // DPAPI's version, and the mark Windows puts before a purpose's blob.
        assert!(open_with_key(&K, Purpose::JobCookie, &[1, 0, 0, 0, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9]).is_err());
        assert!(open_with_key(&K, Purpose::JobCookie, b"VG2\0\x01\0\0\0abcdefghijklmnopqrstuvwxyz").is_err());
    }

    #[test]
    fn only_a_whole_key_is_taken_from_the_keyring() {
        let of = |b: &[u8]| key_of(b).map(|k| *k);
        assert_eq!(of(hex::encode(K).as_bytes()), Some(K));
        assert_eq!(of(format!("{}\n", hex::encode(K)).as_bytes()), Some(K));
        assert_eq!(of(b""), None);
        assert_eq!(of(&hex::encode(K).as_bytes()[..62]), None);
        assert_eq!(of(b"not a key"), None);
        assert_eq!(of(&[0xff, 0xfe]), None);
        // A whole number of bytes, but not 32 of them.
        assert_eq!(of(hex::encode([7u8; 33]).as_bytes()), None);
    }

    fn found(created: Option<u64>, ours: bool, path: &str, k: u8) -> Found {
        Found { created, ours, path: path.into(), key: Zeroizing::new([k; KEY_LEN]) }
    }

    /// I4: among several matching items the one VoltGet made wins (its label
    /// and a readable creation time), the oldest of those, whatever order the
    /// keyring lists them in; one item is taken as it is.
    #[test]
    fn the_choice_among_several_items_is_stable() {
        let take = |v: Vec<Found>| pick(v).map(|k| k[0]);
        assert_eq!(take(vec![]), None);
        assert_eq!(take(vec![found(None, false, "/a", 1)]), Some(1), "a single item is the key, as before");
        // Two VoltGets made one each at the same moment: both take the oldest.
        let a = || vec![found(Some(200), true, "/b", 2), found(Some(100), true, "/a", 1)];
        let b = || vec![found(Some(100), true, "/a", 1), found(Some(200), true, "/b", 2)];
        assert_eq!(take(a()), Some(1));
        assert_eq!(take(b()), Some(1));
        // An item planted with another label, older, or one whose creation
        // time cannot be read, does not win over VoltGet's own.
        assert_eq!(take(vec![found(Some(1), false, "/planted", 9), found(Some(500), true, "/mine", 3)]), Some(3));
        assert_eq!(take(vec![found(None, true, "/noage", 9), found(Some(500), true, "/mine", 3)]), Some(3));
        // Equal in all else: the first by path.
        assert_eq!(take(vec![found(Some(5), true, "/z", 8), found(Some(5), true, "/m", 4)]), Some(4));
    }

    /// I3: a prompt's answer is believed only from the unique name that
    /// answered VoltGet's call.
    #[test]
    fn a_signal_is_the_services_only_from_its_unique_name() {
        assert!(from_service_sender(":1.42", Some(":1.42")));
        assert!(!from_service_sender(":1.42", Some(":1.43")), "another connection of this user");
        assert!(!from_service_sender(":1.42", None), "no sender");
        assert!(!from_service_sender(":1.42", Some("org.freedesktop.secrets")), "a well-known name is not a sender");
        assert!(!from_service_sender("", Some("")), "no known service");
    }

    /// N4: while one caller asks, the others wait for the service's answer
    /// only (bounded, counted from the ask), and never for the user at the
    /// prompt; a refusal is remembered, and the service is asked again after it.
    #[test]
    fn only_one_caller_asks_and_nobody_else_waits_for_the_user() {
        let now = Instant::now();
        let mut state = Key::NotAsked;
        assert!(matches!(next_step(&mut state, now), Next::Ask));
        assert!(matches!(state, Key::Asking { prompting: false, .. }));
        let later = |s| now + Duration::from_secs(s);
        assert!(matches!(next_step(&mut state, later(3)), Next::Wait(d) if d == OTHERS_WAIT - Duration::from_secs(3)), "the service's answer is near");
        assert!(matches!(next_step(&mut state, now + OTHERS_WAIT), Next::Fail(_)), "a service that hangs holds nobody up for ever");
        state = Key::Asking { since: now, prompting: true };
        assert!(matches!(next_step(&mut state, later(1)), Next::Fail(_)), "the user at the prompt is not waited for");
        state = Key::Refused(now);
        assert!(matches!(next_step(&mut state, later(10)), Next::Fail(_)));
        assert!(matches!(next_step(&mut state, now + ASK_AGAIN_AFTER + Duration::from_secs(1)), Next::Ask));
        state = Key::Have(Zeroizing::new(K));
        assert!(matches!(next_step(&mut state, now), Next::Use(k) if *k == K));
    }

    /// With a Secret Service on the session bus (a desktop, or the test
    /// machine's keyring daemon): the key is made once and found again, and
    /// the public calls seal and open with it. Without one there is nothing
    /// to ask, and `seal` must refuse rather than write a secret unsealed.
    #[test]
    fn the_secret_service_keeps_one_key_or_nothing_is_sealed() {
        match fetch() {
            Ok(first) => {
                assert_eq!(fetch().unwrap(), first, "the same key at the next start");
                let sealed = seal(Purpose::DebridToken, b"token-123").unwrap();
                assert_eq!(open(Purpose::DebridToken, &sealed).unwrap(), b"token-123");
                assert_eq!(open_with_key(&first, Purpose::DebridToken, &sealed).unwrap(), b"token-123");
                // Secrets used in the same moment as the first ask are sealed
                // too: they wait for its answer.
                *lock() = Key::NotAsked;
                let at_once: Vec<_> = (0..8).map(|_| std::thread::spawn(|| seal(Purpose::SiteLogin, b"hunter2"))).collect();
                for t in at_once {
                    let sealed = t.join().unwrap().expect("sealed while the key was being asked for");
                    assert_eq!(open_with_key(&first, Purpose::SiteLogin, &sealed).unwrap(), b"hunter2");
                }
                eprintln!("Secret Service: present, key kept");
            }
            Err(e) => {
                eprintln!("Secret Service: none here ({e})");
                assert!(seal(Purpose::DebridToken, b"token-123").is_err());
            }
        }
    }
}
