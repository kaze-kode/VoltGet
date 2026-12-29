# Security review of VoltGet for Android 0.1.0-preview.3

Scope: the app (`apps/android`), the door to the engine (`crates/voltget-android`), what was changed in the engine for
Android, and the package. The engine itself is the one five earlier audits covered; its fixes and their tests are in
this branch (last section). Done by reading the code and by tests on devices; no outside reviewer, no fuzzing and no
dynamic scanner (HawkScan has no key here, and scans web services, which this app does not offer). The libraries were
checked against a public database of known weaknesses, see "Libraries".

## Who could attack, and what stands in the way

| Who | What they could try | What stops it | Proof |
|---|---|---|---|
| Another app on the phone | Start a download, or make VoltGet open a file, by intent | An intent only fills the add sheet; the person confirms. Only web, FTP and magnet addresses are links. The engine is told the address came from somebody else, so plain http after https and addresses inside the network are refused or asked about | `WindowTest.aSharedLinkIsDownloadedOnlyWhenThePersonSaysSo`, `LinksTest` |
| Another app | Press the notification's buttons, start the services | Receiver and service are not exported; the job service needs `BIND_JOB_SERVICE`, which only Android holds; pending intents are immutable | Manifest |
| A web page in the in-app browser | Reach the app or the phone's files | No script interface, no file or content access, no geolocation, no mixed content; a bad certificate is refused with no way around it; `intent:` and `market:` links open nothing | `BrowserScreen.kt` |
| A web page | Change what the person is about to confirm, or open the sheet for ever | **Found here and fixed**, see below | `WindowTest.aPageCannotChangeTheSheetOrOpenItAgain` |
| A web page | End the app by crashing its own process | **Found here and fixed** | `WindowTest.aPageThatCrashesDoesNotTakeTheAppWithIt`; also seen for real on the Android 14 emulator |
| A download server | Write outside the folder, hide an extension, fill the disk, send other content on resume | The engine: names cleaned, links not followed, free space checked first, validators and checksums | `EngineTest.aHostileNameStaysInTheFolder`, `aWrongChecksumFailsTheDownload`, the engine's tests |
| A server, through a redirect | Get the page's cookie or the login | A cookie goes with the one address it was taken for; change the address and it stays behind. A typed password is never in the saved state Android writes to disk. Redirects drop credentials in the engine | `AddSheet.kt` (`with`), engine tests |
| A thief with the phone or its backup | Read saved logins | Sealed with ChaCha20-Poly1305; the key is wrapped by a Keystore key that does not leave the device, in a folder no backup includes. Without a Keystore nothing is saved | `EngineTest.aSavedPasswordIsNotReadableOnTheDisk`, `theKeyIsTheSameEveryTimeAndNotOnTheDisk` |
| A web page in the in-app browser | Hand over a file it made itself, with a hostile name or without end | Only after a touch; 100 MB at most; the name loses folders, hidden dots and letters that turn the reading direction; an existing file is never replaced; the page gets no function of the app, the app asks the page | `PartsTest`, `FeatureTest.aFileThePageMadeIsSaved` |
| A web page or an advertisement | Open windows, or a sign-in window that looks like another site's | A window opens only on a touch, as a tab whose address can be seen; the sign-in window names the host that asks, and the answer goes to that host only and is not kept | `FeatureTest.aLinkWithAWindowOfItsOwnOpensATab`, `aServersSignInWindowIsAnswered` |
| A media stream | Break the program that reads it | Android reads streams in a process of its own without rights (`media.extractor`); VoltGet only copies samples from it. Every count and size is checked before memory is taken | `MediaToolTest`, `MediaToolUnitTest` |
| A server giving a new address for an old download | Mix two files | Size and validators are compared before anything is written; "cannot tell" may only start over | `FeatureTest.aNewAddressGoesOnFromWhereTheOldOneWas`, engine tests |
| Somebody with the phone after a private tab | Read where it was | Private tabs have a cookie jar of their own that is deleted with the last of them, also at the next start; never in history or in the kept tabs. Without that feature in the WebView there are no private tabs | `FeatureTest.aPrivateTabHasCookiesOfItsOwnAndLeavesNoHistory` |
| Somebody looking at the lock screen | Read what is downloaded | The notifications are private: content only after unlocking | `Notifications.kt` |

## Libraries (2026-12-13)

275 packages (Rust and Java) and OpenSSL 3.6.5 were looked up in the OSV database by name and version. Four notes came back,
none of which the app can reach:

| Package | Note | Why it does not apply |
|---|---|---|
| `quick-xml` 0.37.5 | RUSTSEC-2026-0194: time grows with the square of the attributes of one element | VoltGet reads a DASH manifest only up to a size, and refuses an element with more than 128 attributes |
| `quick-xml` 0.37.5 | RUSTSEC-2026-0195: memory without limit in `NsReader` | `NsReader` is not used |
| `tokio` 1.53.1 | RUSTSEC-2026-0386: `AsyncFd` may break a rule of ownership | `AsyncFd` is not used by VoltGet |
| `chrono` 0.4.45 | RUSTSEC-2026-0543: no longer maintained | No fault is known. To be replaced on all systems |

The same versions are in the Windows and Linux engine. `quick-xml` should be updated there too.

## Found and fixed in preview.3

1. **A page's file name was cut by letters, not bytes**, so a long Arabic or emoji name could not be saved.
2. **A copy that ran out of room left part of a file** under its final name. It is removed now.

A second reading of the new code, by somebody who had not written it, found these. All are corrected; none was in an
earlier preview unless it says so.

3. **Private tabs shared one cookie jar for as long as the app ran.** Android does not delete a jar that was in use, and
   the failure was not looked at. Now the next private tab gets a jar that was never used, the old one is emptied at
   once, and it is deleted at the next start of the browser.
4. **A sign-in was remembered for a host**, so a password typed for `https://` filled the sheet for a plain `http://`
   address or another port of it, and one from a private tab that of an ordinary one. Now by scheme, host and port,
   private tabs apart.
5. **A page could fill the history with addresses of two million letters** until the app had no memory left, at its next
   start too. Longer ones than 4,000 letters are not kept.
6. **Under a VPN the transfer job never started** (in preview.1 and 2 too). The download ran only while VoltGet was open.
7. **A refusal of the running service ended the app**, on Android 15 after a restart of the phone. It is answered, and
   the ordinary job takes over.
8. A pattern such as `[01-12]` in an address **a page** chose is part of the name, not twelve addresses.

## Found and fixed in preview.1

1. **A page could swap the link in the open add sheet** (and open it again and again). A download event replaced the
   sheet's content while the person's finger was on its way to Download. A page now offers one download for each touch
   or typed address, and none while a sheet is open. On the code before, the test fails with the swapped address.
2. **A crashed page ended VoltGet and its running downloads.** Android ends an app that does not answer
   `onRenderProcessGone`. VoltGet now closes that view and goes on.
3. **The native library refused nothing at build time:** a missing symbol showed only when a phone loaded it. The link
   now fails instead, and the build script also refuses extra exports, extra libraries and paths of the build machine.

## Accepted, with the reason

- **Plain http is allowed.** Many file servers speak nothing else. The sheet says so before the download, and an
  address a page chose is asked about.
- **The name beside a shared link ("from ...") is what the sharing app says, not proof.** Android hands on the referrer
  that app may set itself, so it can claim another app's name. It is shown in the sheet's title and used for nothing
  else: no rule, no link check and no default depends on it.
- **Any app the person shares a file with can read that file.** That is what sharing is. Only the download folders can
  be shared from; VoltGet's own data cannot (`EngineTest.theAppsOwnFilesCannotBeShared`).
- **On Android 8 and 9 another app may come to the front at any time** and could bring up a filled sheet as the person
  taps. Android 10 stopped that. The link is shown in the sheet.
- **Overlays.** Android 12 blocks touches that pass through another app's overlay. On older versions VoltGet does not,
  because it would also block screen dimmers.
- **Safe Browsing** is on in the WebView, as Android ships it; Google's service checks the addresses of visited pages.
- **No certificate pinning:** a downloader visits any server.

## Permissions

Not permissions, but declared beside them: two `<queries>` entries let VoltGet see the names of apps that open web pages
(`VIEW`, https, browsable) and of apps that take shared text (`SEND`, text/plain), only to name the app a link came
from. VoltGet keeps no list of the installed apps and sends none anywhere.

`INTERNET`, `ACCESS_NETWORK_STATE`, `CHANGE_NETWORK_STATE` (to ask for mobile data beside Wi-Fi), `POST_NOTIFICATIONS`,
`RUN_USER_INITIATED_JOBS`, `FOREGROUND_SERVICE`, storage (Android 8 to 10). New in preview.3:
`FOREGROUND_SERVICE_DATA_SYNC` (a schedule's downloads on Android 14 and later), `SCHEDULE_EXACT_ALARM` (off until the
person allows it in the system's settings; asked only where a schedule is made), `RECEIVE_BOOT_COMPLETED` (its receiver
is switched off while there is nothing to go on with), `WAKE_LOCK` (while a file is coming in through the service). No location, no contacts, no list of apps, no "all files", no
installing of packages, no exemption from battery saving.

Google Play asks for a declaration of the `dataSync` service, and looks at `SCHEDULE_EXACT_ALARM`.

## The engine's earlier findings on this branch

The branch starts from `e0a3cd80`, which holds the fixes of audit runs 2 to 5, so their regression tests are here
and compile into the same library. What was run again for Android is in the development records.
