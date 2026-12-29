// SPDX-License-Identifier: AGPL-3.0-only
//! Options › MCP & CLI: what AI agents and scripts may do in VoltGet, and how
//! each is connected. The settings are the Core's (`automation`); an agent has
//! no way to change them.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_json::{json, Value};
use voltget_app_api::automation::AutomationSettings;

use super::build::{button, icon_button, text, CtlExt, Page, STACK};
use super::{pages_privacy, Ctl, Cx, Put, J};
use crate::app;

/// The command line's program, where VoltGet's installer puts it.
fn cli() -> PathBuf {
    let name = if cfg!(windows) { "voltget-cli.exe" } else { "voltget-cli" };
    std::env::current_exe().ok().and_then(|p| Some(p.parent()?.join(name))).unwrap_or_else(|| name.into())
}

pub fn load(c: &Rc<Ctl>, put: &Put) {
    pages_privacy::load_local_api(c, put);
    let core = app::core();
    let data = app::shared().data_dir.clone();
    app::spawn(
        async move {
            let s = core.automation_status();
            let program = cli();
            json!({
                "settings": core.automation().await,
                "ready": s.agents_ready,
                "connections": s.agent_connections,
                "found": program.is_file(),
                "program": program,
                // Only when it is not where the command line looks by itself.
                "data": (data != voltget_app_api::default_data_dir()).then_some(data),
            })
        },
        put("mcp"),
    );
}

/// What an app has to run: the program, then its arguments.
fn server(st: &Value) -> (String, Vec<String>) {
    let mut args = vec!["mcp".to_string()];
    if !st.st("data").is_empty() {
        args.extend(["--data".into(), st.st("data").to_string()]);
    }
    (st.st("program").to_string(), args)
}

/// One line for a terminal that adds it to an app.
fn command(app: &str, st: &Value) -> String {
    let quoted = |s: &str| if s.contains(|c: char| !c.is_ascii_alphanumeric() && !"-_./:\\".contains(c)) { format!("\"{s}\"") } else { s.to_string() };
    let (program, args) = server(st);
    let rest: Vec<String> = args.iter().map(|a| quoted(a)).collect();
    format!("{app} mcp add voltget -- \"{program}\" {}", rest.join(" "))
}

/// The configuration for apps that keep one: `mcpServers` in most, `servers`
/// in VS Code.
fn config(under: &str, st: &Value) -> String {
    let (command, args) = server(st);
    serde_json::to_string_pretty(&json!({ under: { "voltget": { "command": command, "args": args } } })).unwrap_or_default()
}

const CLI_EXAMPLES: &str = "voltget-cli add https://example.com/file.iso --tag work\nvoltget-cli list --state failed\nvoltget-cli wait 12 --timeout 600\nvoltget-cli stats --days 30 --json";

/// What each Copy button copies, by its name.
fn sample(what: &str, st: &Value) -> Option<String> {
    Some(match what {
        "claude" => command("claude", st),
        "codex" => command("codex", st),
        "cursor" => config("mcpServers", st),
        "vscode" => config("servers", st),
        "cli" => CLI_EXAMPLES.into(),
        "program" => st.st("program").to_string(),
        _ => return None,
    })
}

pub fn page(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let Some(st) = cx.data("mcp") else { return };
    let s = st.at("settings");
    let on = s.bo("mcp_enabled");
    let free = !cx.busy;
    let copied = |p: &mut Page, name: &str, what: &str, gap: f32| {
        p.g(gap).line(vec![text(name).fr(1.0), button(&format!("mcp.copy:{what}"), &t.s("common.copy")).icon("copy").gap(8.0)], 2);
        p.g(6.0).pre(&sample(what, st).unwrap_or_default());
    };

    p.section(&t.s("mcp.title"), &t.s("mcp.help"));
    let state = match (on, st.bo("ready")) {
        (true, true) => t.t("mcp.ready", &[("count", st.un("connections").unwrap_or(0).to_string().into())]),
        (true, false) => t.s("localApi.notListening"),
        _ => t.s("mcp.enabledHelp"),
    };
    p.check("mcp.on", &t.s("mcp.enabled"), &state, on, free);
    p.help(&t.s("mcp.never"));

    p.fresh().section(&t.s("mcp.may"), "");
    p.check("mcp.add", &t.s("mcp.add"), &t.s("mcp.addHelp"), s.bo("add"), free && on);
    p.check("mcp.seeAll", &t.s("mcp.seeAll"), &t.s("mcp.seeAllHelp"), s.bo("see_all"), free && on);
    p.check("mcp.manage", &t.s("mcp.manage"), "", s.bo("manage"), free && on && s.bo("see_all"));
    p.check("mcp.limits", &t.s("mcp.limits"), "", s.bo("limits"), free && on);

    p.fresh().section(&t.s("mcp.folders"), &t.s("mcp.foldersHelp"));
    for (i, f) in s.arr("folders").iter().filter_map(Value::as_str).enumerate() {
        p.g(if i == 0 { STACK } else { 4.0 }).line(vec![text(f).ltr().truncate().fr(1.0), icon_button(&format!("mcp.folder.remove:{i}"), "trash", &t.s("common.remove")).on(free).gap(8.0)], 2);
    }
    p.actions_start(vec![button("mcp.folder.add", &t.s("mcp.addFolder")).icon("folder-open").on(free && on)]);

    p.fresh().section(&t.s("mcp.connect"), &t.s("mcp.connectHelp"));
    if !st.bo("found") {
        p.help_tone(&t.s("mcp.cliMissing"), 3);
    }
    copied(p, "Claude Code", "claude", STACK);
    copied(p, "Codex", "codex", STACK + 4.0);
    copied(p, "Cursor (mcp.json)", "cursor", STACK + 4.0);
    copied(p, "VS Code (mcp.json)", "vscode", STACK + 4.0);

    pages_privacy::local_api(p, cx);
    p.check("mcp.scriptsDelete", &t.s("mcp.scriptsDelete"), &t.s("mcp.scriptsDeleteHelp"), s.bo("scripts_delete_files"), free);
    copied(p, &t.s("mcp.cliPath"), "program", STACK + 4.0);
    copied(p, "voltget-cli", "cli", STACK + 4.0);
}

/// The settings with one of them changed; `None` for a control not here.
fn changed(mut a: AutomationSettings, id: &str, on: bool) -> Option<AutomationSettings> {
    match id {
        "mcp.on" => a.mcp_enabled = on,
        "mcp.add" => a.add = on,
        // What cannot be seen cannot be controlled.
        "mcp.seeAll" => (a.see_all, a.manage) = (on, a.manage && on),
        "mcp.manage" => a.manage = on,
        "mcp.limits" => a.limits = on,
        "mcp.scriptsDelete" => a.scripts_delete_files = on,
        _ => {
            let i: usize = id.strip_prefix("mcp.folder.remove:")?.parse().ok()?;
            if i >= a.folders.len() {
                return None;
            }
            a.folders.remove(i);
        }
    }
    Some(a)
}

fn save(c: &Rc<Ctl>, change: impl FnOnce(AutomationSettings) -> Option<AutomationSettings> + Send + 'static) {
    let core = app::core();
    c.run(
        async move {
            match change(core.automation().await) {
                Some(a) => core.set_automation(a).await.map_err(Into::into),
                None => Ok(()),
            }
        },
        |c, _| c.load("mcp"),
    );
}

pub fn act(c: &Rc<Ctl>, id: &str, v: &str) -> bool {
    if !id.starts_with("mcp.") {
        return false;
    }
    if let Some(what) = id.strip_prefix("mcp.copy:") {
        let of = c.data.borrow().get("mcp").and_then(|st| sample(what, st));
        if of.is_some_and(|s| crate::shellops::copy_text(&s)) {
            c.toast(app::lang().s("browser.copied"), 0);
        }
    } else if id == "mcp.folder.add" {
        c.pick(rfd::FileDialog::new(), crate::aside::Ask::Folder, |c, f| {
            save(c, move |mut a| {
                a.folders.push(Path::new(&f).to_string_lossy().into_owned());
                Some(a)
            });
        });
    } else {
        let (id, on) = (id.to_string(), super::on(v));
        save(c, move |a| changed(a, &id, on));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(data: Value) -> Value {
        json!({ "program": "C:\\Users\\A B\\VoltGet\\voltget-cli.exe", "data": data })
    }

    #[test]
    fn what_is_copied_runs_as_it_stands() {
        assert_eq!(sample("claude", &st(Value::Null)).unwrap(), "claude mcp add voltget -- \"C:\\Users\\A B\\VoltGet\\voltget-cli.exe\" mcp");
        assert!(sample("codex", &st(json!("D:\\my data"))).unwrap().ends_with("voltget-cli.exe\" mcp --data \"D:\\my data\""));
        for (what, under) in [("cursor", "mcpServers"), ("vscode", "servers")] {
            let v: Value = serde_json::from_str(&sample(what, &st(json!("D:\\d"))).unwrap()).unwrap();
            assert_eq!(v[under]["voltget"], json!({ "command": "C:\\Users\\A B\\VoltGet\\voltget-cli.exe", "args": ["mcp", "--data", "D:\\d"] }));
        }
    }

    #[test]
    fn a_box_changes_its_own_setting_and_control_goes_with_sight() {
        let a = AutomationSettings { see_all: true, manage: true, folders: vec!["C:\\a".into(), "C:\\b".into()], ..Default::default() };
        let b = changed(a.clone(), "mcp.seeAll", false).unwrap();
        assert!(!b.see_all && !b.manage);
        assert_eq!(changed(a.clone(), "mcp.folder.remove:0", false).unwrap().folders, ["C:\\b"]);
        assert!(changed(a.clone(), "mcp.folder.remove:9", false).is_none());
        let c = changed(a.clone(), "mcp.on", true).unwrap();
        assert_eq!(AutomationSettings { mcp_enabled: false, ..c }, a, "nothing else");
    }
}
