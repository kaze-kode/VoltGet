// SPDX-License-Identifier: AGPL-3.0-only
//! `mp3scan <file>…` — the independent MP3 frame check (`voltget_media::mp3`)
//! as a command, for benchmarks and evidence. Prints one JSON line per file.

fn main() {
    let mut failed = false;
    for path in std::env::args().skip(1) {
        let r = std::fs::File::open(&path).map_err(|e| e.to_string()).and_then(|f| voltget_media::mp3::scan(std::io::BufReader::new(f)).map_err(|e| e.to_string()));
        match r {
            Ok(rep) => println!("{}", serde_json::json!({ "file": path, "ok": true, "report": rep })),
            Err(e) => {
                failed = true;
                println!("{}", serde_json::json!({ "file": path, "ok": false, "error": e }));
            }
        }
    }
    std::process::exit(i32::from(failed));
}
