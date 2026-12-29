// SPDX-License-Identifier: AGPL-3.0-only
//! The setup's command line.
//!
//! | Argument | Meaning |
//! |---|---|
//! | `/P` | passive: the Installing screen only, no questions (the in-app updater) |
//! | `/UPDATE` | install over the installed copy, keeping its scope, folder and choices |
//! | `/R` | start VoltGet when done (and again if the update did not take) |
//! | `/S` | silent: no window; exit code says what happened |
//! | `/CURRENTUSER`, `/ALLUSERS` | the scope (silent; Just me by default) |
//! | `/D=<folder>` | the folder (last, unquoted, as NSIS: it takes the rest of the line) |
//! | `/NODESKTOPSHORTCUT`, `/STARTWITHWINDOWS`, `/LAUNCH` | the options (silent) |
//! | `/LANG=<tag or LCID>` | the installer language (`ar`, `pt-BR`, `1025`): preselected on the language screen, used by a passive window, recorded for VoltGet's first launch; one of the sixteen, before `/D=` |
//!
//! `/P /UPDATE /R` is the in-app updater's fixed contract
//! (`crates/voltget-update/src/launch.rs`), unchanged.
//!
//! The elevated helper is `--elevated-helper --parent <pid> --req <hex> --evt <hex>`,
//! parsed strictly: anything else is not a helper and is refused.

use voltget_installer::lang;
use voltget_installer::scope::Scope;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelperArgs {
    pub parent: u32,
    pub req: usize,
    pub evt: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Args {
    pub silent: bool,
    pub passive: bool,
    pub update: bool,
    pub restart: bool,
    pub scope: Option<Scope>,
    pub dir: Option<String>,
    pub no_desktop: bool,
    pub autostart: bool,
    pub launch: bool,
    /// `/LANG=`: a tag of `lang::LANGUAGES`.
    pub lang: Option<&'static str>,
    /// Started again unelevated by an elevated copy of itself: do not relaunch.
    pub no_relaunch: bool,
    pub helper: Option<HelperArgs>,
}

/// Exit codes of a silent install.
pub mod exit {
    pub const OK: i32 = 0;
    pub const FAILED: i32 = 1;
    pub const USAGE: i32 = 2;
    pub const DECLINED: i32 = 3;
    pub const CONFLICT: i32 = 4;
    pub const IN_USE: i32 = 5;
}

pub fn parse(raw: &[String]) -> Result<Args, String> {
    if raw.first().map(|a| a == "--elevated-helper").unwrap_or(false) {
        return parse_helper(&raw[1..]).map(|h| Args { helper: Some(h), ..Args::default() });
    }
    let mut a = Args::default();
    let mut i = 0;
    while i < raw.len() {
        let arg = &raw[i];
        let up = arg.to_ascii_uppercase();
        if up.starts_with("/LANG=") {
            a.lang = Some(lang::parse(&arg[6..]).ok_or_else(|| format!("unknown language {}", &arg[6..]))?.tag);
            i += 1;
            continue;
        }
        if up.starts_with("/D=") {
            // The rest of the line, spaces included.
            let mut d = arg[3..].to_string();
            for more in &raw[i + 1..] {
                d.push(' ');
                d.push_str(more);
            }
            a.dir = Some(d);
            break;
        }
        match up.as_str() {
            "/S" => a.silent = true,
            "/P" => a.passive = true,
            "/UPDATE" => a.update = true,
            "/R" => a.restart = true,
            "/CURRENTUSER" => a.scope = Some(Scope::User),
            "/ALLUSERS" => a.scope = Some(Scope::Machine),
            "/NODESKTOPSHORTCUT" => a.no_desktop = true,
            "/STARTWITHWINDOWS" => a.autostart = true,
            "/LAUNCH" => a.launch = true,
            "/NORELAUNCH" => a.no_relaunch = true,
            other => return Err(format!("unknown argument {other}")),
        }
        i += 1;
    }
    Ok(a)
}

fn parse_helper(rest: &[String]) -> Result<HelperArgs, String> {
    let bad = || "not a helper invocation".to_string();
    if rest.len() != 6 || rest[0] != "--parent" || rest[2] != "--req" || rest[4] != "--evt" {
        return Err(bad());
    }
    let parent: u32 = rest[1].parse().map_err(|_| bad())?;
    let hex = |s: &str| if s.len() <= 16 && !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit()) { usize::from_str_radix(s, 16).map_err(|_| bad()) } else { Err(bad()) };
    let (req, evt) = (hex(&rest[3])?, hex(&rest[5])?);
    if parent == 0 || req == 0 || evt == 0 || req == evt {
        return Err(bad());
    }
    Ok(HelperArgs { parent, req, evt })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Vec<String> {
        s.split(' ').filter(|x| !x.is_empty()).map(String::from).collect()
    }

    #[test]
    fn the_updaters_contract_is_understood() {
        let a = parse(&v("/P /UPDATE /R")).unwrap();
        assert!(a.passive && a.update && a.restart && !a.silent);
    }

    #[test]
    fn silent_installs_take_scope_folder_and_options() {
        let a = parse(&v(r"/S /ALLUSERS /NODESKTOPSHORTCUT /STARTWITHWINDOWS /D=D:\Program Files\Volt Get")).unwrap();
        assert_eq!(a.scope, Some(Scope::Machine));
        assert_eq!(a.dir.as_deref(), Some(r"D:\Program Files\Volt Get"));
        assert!(a.silent && a.no_desktop && a.autostart);
        assert!(parse(&v("/S /FORMAT-C")).is_err());
    }

    #[test]
    fn the_language_is_one_of_the_sixteen_or_refused() {
        assert_eq!(parse(&v("/LANG=ar")).unwrap().lang, Some("ar"));
        assert_eq!(parse(&v(r"/S /lang=1041 /D=C:\Apps\VoltGet")).unwrap().lang, Some("ja"));
        assert_eq!(parse(&v("/P /UPDATE /R")).unwrap().lang, None);
        for bad in ["/LANG=pl", "/LANG=", "/LANG=1045", "/LANG=en;calc"] {
            assert!(parse(&v(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_helper_is_parsed_strictly() {
        let h = parse(&v("--elevated-helper --parent 1234 --req 1a4 --evt 1b8")).unwrap().helper.unwrap();
        assert_eq!(h, HelperArgs { parent: 1234, req: 0x1a4, evt: 0x1b8 });
        for bad in ["--elevated-helper", "--elevated-helper --parent 1 --req 2", "--elevated-helper --parent x --req 1 --evt 2", "--elevated-helper --parent 1 --req 2 --evt 2", "--elevated-helper --parent 1 --req zz --evt 2 --extra 1"] {
            assert!(parse(&v(bad)).is_err(), "{bad}");
        }
    }
}
