// SPDX-License-Identifier: AGPL-3.0-only
//! About VoltGet (AboutWindow.tsx), with Slint's attribution.

use std::cell::RefCell;

use slint::ComponentHandle;

use crate::app;
use crate::frame::FrameSpec;
use crate::AboutWindow;

thread_local! {
    static OPEN: RefCell<Option<AboutWindow>> = const { RefCell::new(None) };
}

/// Who makes VoltGet: the same name in About, the installers and the packages.
pub const PUBLISHER: &str = "KazeKode";

/// The release, as About, the installer and Android name it: `V1.0.0 Final`.
/// Never translated. The number alone stays what programs compare.
pub fn release_name(version: &str) -> String {
    format!("V{version} Final")
}

/// Which build of a version this is, when the installer build said so
/// (`VOLTGET_BUILD_ID`, the source commit): two builds of one version can be
/// told apart. Under Legal notices; never translated.
fn build_line(version: &str, build: Option<&str>) -> String {
    build.filter(|b| !b.is_empty()).map(|b| format!("VoltGet {version} ({b})")).unwrap_or_default()
}

/// What the window says of VoltGet.
pub(crate) fn fill(w: &AboutWindow, t: &crate::i18n::I18n, version: &str, build: Option<&str>) {
    w.set_version(release_name(version).into());
    w.set_made_by(t.t("about.developedBy", &[("name", PUBLISHER.into())]).into());
    w.set_build(build_line(version, build).into());
    w.set_arabic_font(if cfg!(windows) { "Segoe UI" } else { "" }.into());
}

/// The updater moved: the card says where it stands.
pub fn on_update(status: &voltget_app_api::update::UpdateStatus) {
    let Some(w) = OPEN.with(|o| o.borrow().as_ref().map(|w| w.clone_strong())) else { return };
    use voltget_app_api::update::UpdateState as S;
    if !status.configured || status.state == S::Idle {
        return;
    }
    let (tone, title, body) = crate::tools::update_card(&app::lang(), status);
    w.set_update_tone(tone);
    w.set_update_title(title.into());
    w.set_update_body(body.into());
    w.set_can_check(!matches!(status.state, S::Checking | S::Installing));
}

pub fn open() {
    if let Some(w) = OPEN.with(|o| o.borrow().as_ref().map(|w| w.clone_strong())) {
        let _ = w.show();
        crate::windows::bring_forward(w.window());
        return;
    }
    let w = AboutWindow::new().expect("the About window");
    crate::globals!(w);
    let t = app::lang();
    fill(&w, &t, &app::shared().version, option_env!("VOLTGET_BUILD_ID"));
    // This build's updater: without a release source, say so (as the
    // WebView2 About does) and offer no check.
    // A copy something else updates (updater.rs): no button and no card.
    w.set_show_updates(crate::updater::offered());
    let configured = crate::updater::config(&app::shared().version).source.is_some();
    w.set_can_check(configured);
    if !configured && crate::updater::offered() {
        w.set_update_tone(1);
        w.set_update_title(t.s("about.update.unavailable").into());
        w.set_update_body(t.s("update.notConfigured").into());
    }
    w.on_close_request(close);
    w.window().on_close_requested(|| {
        close();
        slint::CloseRequestResponse::HideWindow
    });
    let ww = w.as_weak();
    w.on_minimize(move || {
        if let Some(w) = ww.upgrade() {
            w.window().set_minimized(true);
        }
    });
    let ww = w.as_weak();
    w.on_tell_friend(move || {
        let Some(w) = ww.upgrade() else { return };
        let t = app::lang();
        match crate::invite::invite_compose() {
            Ok(()) => w.set_invite_note("".into()),
            Err(e) => w.set_invite_note(t.s(if e.kind == crate::invite::NO_MAIL_APP { "about.noMailApp" } else { "about.mailFailed" }).into()),
        }
    });
    let ww = w.as_weak();
    w.on_check_updates(move || {
        // round 98 (M9): the same check as Help › Check for Updates, its answer here in About's own card
        // (AboutUpdate.tsx). It went to a dialog in the main window, behind this one; nothing changed here,
        // and with the main window in the tray nothing happened at all. No second check while one runs.
        let Some(w) = ww.upgrade() else { return };
        let Some(svc) = app::core().updater() else { return };
        // The answer comes through `on_update`. What is known already (a
        // release waiting, a download on its way) opens where it can be used.
        use voltget_app_api::update::UpdateState as S;
        if matches!(svc.status().state, S::Available | S::Downloading | S::Verifying | S::Ready) {
            crate::windows::show_main();
            crate::updater::open();
            return;
        }
        w.set_can_check(false);
        app::spawn(async move { svc.check(true).await }, |status| {
            if status.state == S::Available {
                crate::windows::show_main();
                crate::updater::open();
            }
        });
    });
    // Help › Legal › Third-party notices (AboutWindow.tsx: `openTool('help', { article: 'legal' })`)
    w.on_view_notices(|| crate::windows::open_tool("help:legal", None));
    if let Some(m) = crate::windows::main() {
        crate::windows::center_on(w.window(), m.win.window(), (420.0, 600.0));
    }
    let _ = w.show();
    let ww = w.as_weak();
    crate::frame::attach(&w, FrameSpec { caption: 34.0, buttons: 2, max_index: None, resizable: false, start_hole: 0.0 }, app::dark(), move |s| {
        if let Some(w) = ww.upgrade() {
            w.set_inactive(!s.active);
        }
    });
    OPEN.with(|o| *o.borrow_mut() = Some(w));
}

fn close() {
    if let Some(w) = OPEN.with(|o| o.borrow_mut().take()) {
        let _ = w.hide();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn about_names_the_build_when_there_is_one() {
        assert_eq!(super::build_line("1.0.0", None), "");
        assert_eq!(super::build_line("1.0.0", Some("")), "");
        assert_eq!(super::build_line("1.0.0", Some("637eaf5a")), "VoltGet 1.0.0 (637eaf5a)");
    }

    #[test]
    fn about_names_the_release() {
        assert_eq!(super::release_name("1.0.0"), "V1.0.0 Final");
    }

    /// The owner's words, letter for letter, in both languages, and never
    /// looked up in a translation; the developer's name and tagline likewise.
    #[test]
    fn about_carries_the_dedication_as_it_was_given() {
        let ui = include_str!("../ui/about.slint");
        for words in [
            "Engineered to Flow.",
            "In Loving Memory",
            "Dedicated to the loving memory of my father, as an ongoing charity (Sadaqah Jariyah) in his honor. May every benefit this application brings be a source of everlasting reward for him.",
            "صدقة جارية على روح والدي، رحمه الله وغفر له، وجعل كل نفع بهذا العمل في ميزان حسناته.",
        ] {
            assert_eq!(ui.matches(&format!("Text {{ text: \"{words}\";")).count(), 1, "{words}");
        }
        for l in crate::i18n::SUPPORTED {
            assert!(crate::i18n::I18n::new(l).t("about.developedBy", &[("name", super::PUBLISHER.into())]).contains("KazeKode"), "{l}");
        }
    }
}
