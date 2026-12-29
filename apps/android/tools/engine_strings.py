#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""The sentences for what the engine says (errors, why a download waits), taken from the desktop app's translations.

    python tools/engine_strings.py          write app/src/main/res/values*/strings_engine.xml
    python tools/engine_strings.py --check  fail if they are not what the translations give

One source for every system: a sentence corrected there is corrected here. A sentence that names Windows has its Linux
form used ("@linux"); one that names neither is used as it is.
"""
import json, pathlib, sys, xml.sax.saxutils as x

HERE = pathlib.Path(__file__).resolve().parent.parent
LOCALES = HERE.parent / "desktop/src/renderer/src/i18n/locales"
# The desktop app's name of a language, and Android's folder for it.
LANGUAGES = {"en": "values"} | {c: f"values-{c}" for c in ("ar", "de", "es", "fa", "fr", "hi", "it", "ja", "ko", "pl", "ru", "tr", "uk", "vi")} | {
    "id": "values-in", "pt-BR": "values-pt-rBR", "zh-CN": "values-zh-rCN",
}
KEYS = {
    # What torrents do with the proxy
    "proxy_torrents_direct": "options.proxy.torrentsDirect", "proxy_torrents_through": "options.proxy.torrentsThrough",
    # DownloadError.kind
    "error_network": "error.download.network", "error_rejected": "error.download.rejected", "error_auth_required": "error.download.authRequired",
    "error_resource_changed": "error.download.resourceChanged", "error_storage": "error.download.storage", "error_integrity": "error.download.integrity",
    "error_no_interface": "error.download.noInterface", "error_invalid_request": "error.download.invalidRequest", "error_unsupported": "error.download.unsupported",
    "error_internal": "error.download.internal",
    "media_live": "progress.live",
    # DownloadError.code
    "error_http_forbidden": "error.http.forbidden", "error_http_not_found": "error.http.notFound", "error_http_gone": "error.http.gone",
    "error_http_server_error": "error.http.serverError", "error_http_throttled": "error.http.throttled", "error_dns_failed": "error.net.dns",
    "error_tls_failed": "error.net.tls", "error_proxy_auth_rejected": "error.proxy.auth", "error_proxy_failed": "error.proxy.failed",
    "error_insecure_redirect": "error.security.insecureRedirect",
    "error_torrent_invalid": "error.torrent.invalid", "error_torrent_unsafe_path": "error.torrent.unsafePath", "error_torrent_no_peers": "error.torrent.metadata",
    "error_torrent_engine_failed": "error.torrent.engine", "error_torrent_already_added": "error.torrent.alreadyAdded",
    "error_media_drm_protected": "error.media.drmProtected", "error_media_manifest_invalid": "error.media.manifest", "error_media_not_a_stream": "error.media.notAStream",
    "error_source_sign_in_required": "error.source.signIn", "error_source_needs_browser": "error.source.needsBrowser",
    # WaitReason
    "wait_queue_full": "status.waitingReason.queueFull", "wait_queue_stopped": "status.waitingReason.queueStopped", "wait_offline": "status.waitingReason.offline",
    "wait_global_limit": "status.waitingReason.globalLimit", "wait_quota": "status.waitingReason.quota", "wait_excluded_route": "status.waitingReason.excludedRoute@linux", "wait_user": "status.needsConfirmation",
    "wait_retrying": "status.retryWait", "wait_credentials": "status.loginWait", "wait_scheduled": "status.waiting",
}


def flat(d, p=""):
    for k, v in d.items():
        if isinstance(v, dict):
            yield from flat(v, p + k + ".")
        else:
            yield p + k, v


def document(code):
    texts = dict(flat(json.loads((LOCALES / f"{code}.json").read_text("utf-8"))))
    rows = []
    for name, key in KEYS.items():
        text = texts.get(key + "@linux") or texts[key]
        if "{" in text or any(w in text.lower() for w in ("windows", "computer", "pc", "right-click", "\u0643\u0645\u0628\u064a\u0648\u062a\u0631", "\u0648\u064a\u0646\u062f\u0648\u0632")):
            sys.exit(f"{code}: {key} does not fit Android: {text}")
        rows.append(f'    <string name="{name}">{x.escape(text).replace(chr(39), chr(92) + chr(39)).replace(chr(34), chr(92) + chr(34))}</string>')
    return '<?xml version="1.0" encoding="utf-8"?>\n<!-- Written by tools/engine_strings.py from the desktop translations. Do not edit. -->\n<resources>\n' + "\n".join(rows) + "\n</resources>\n"


stale = []
for code, folder in LANGUAGES.items():
    out = HERE / "app/src/main/res" / folder / "strings_engine.xml"
    want = document(code).encode("utf-8")
    if "--check" in sys.argv:
        if not out.exists() or out.read_bytes().replace(b"\r\n", b"\n") != want:
            stale.append(str(out))
    else:
        out.write_bytes(want)
if stale:
    sys.exit("stale: " + ", ".join(stale))
