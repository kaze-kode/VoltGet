// SPDX-License-Identifier: AGPL-3.0-only
//! Check a release before publishing it, exactly as VoltGet will.
//!
//! ```text
//! cargo run -p voltget-update --example verify_release -- \
//!     --manifest windows-x86_64.json --package VoltGet_1.2.3_x64-setup.exe \
//!     --pubkey voltget-update.pub --github Kaze-Kode/VoltGet --site https://voltget.kazekode.com
//! ```
//!
//! Reads the manifest with the bounds, source policies and signature check
//! the app uses, then verifies the package against it: signature, version
//! binding, size and SHA-256. Exit 0 only if VoltGet would accept this
//! release. The public key only: nothing here signs.

use std::process::ExitCode;

use voltget_update::manifest::{self, Rules, Target};
use voltget_update::source::{DistributionSite, GitHubReleases, UpdateSource};
use voltget_update::verify::verify_file;
use voltget_update::TrustedKey;

fn check(args: &[String]) -> Result<String, Box<dyn std::error::Error>> {
    let arg = |name: &str| -> Result<String, String> {
        args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned().ok_or_else(|| format!("{name} is missing"))
    };
    let (manifest_path, package, pubkey) = (arg("--manifest")?, arg("--package")?, arg("--pubkey")?);
    let github = GitHubReleases::parse(&arg("--github")?)?;
    let site = DistributionSite::new(&arg("--site")?)?;
    let bytes = std::fs::read(&manifest_path)?;
    let target = [Target::WINDOWS_X64, Target::LINUX_X64_DEB, Target::LINUX_X64_TAR, Target::ANDROID_ARM64, Target::ANDROID_X64]
        .into_iter()
        .find(|t| manifest_path.ends_with(&format!("{}.json", t.id())) && package.ends_with(t.suffix))
        .ok_or("the manifest's name and the package's kind do not belong together")?;
    // A .pub file's contents are base64 already; a path is read.
    let key_text = std::fs::read_to_string(&pubkey).unwrap_or(pubkey);
    let key = TrustedKey::from_tauri(key_text.trim())?;
    let rules = Rules { target, channel: "stable", primary: github.asset_policy(), mirror: Some(site.asset_policy()) };
    let release = manifest::read(&bytes, &rules, &key)?;
    let mut file = std::fs::File::open(&package)?;
    let size = file.metadata()?.len();
    if size != release.asset.size {
        return Err(format!("the manifest says {} bytes, the package is {size}", release.asset.size).into());
    }
    let sha256 = verify_file(&mut file, &release.asset.signature, &key, &release.version, target.magic)?;
    if sha256 != release.asset.sha256 {
        return Err("the package's SHA-256 is not the manifest's".into());
    }
    Ok(format!("OK: VoltGet {} for {}, serial {}, SHA-256 {sha256}\n  {}\n  {}", release.version, target.id(), release.serial, release.asset.url, release.asset.mirror_url.unwrap_or_default()))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match check(&args) {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("REJECTED: {why}");
            ExitCode::FAILURE
        }
    }
}
