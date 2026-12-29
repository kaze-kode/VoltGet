// SPDX-License-Identifier: AGPL-3.0-only
// The video sites whose pages VoltGet reads with its site reader (yt-dlp)
// instead of as a link: the one list. The extension offers the right-click
// video choice on such a page (menus.js, through VG.mediaSites in
// background.js); VoltGet's Core reads this same file when it is built
// (crates/voltget-app-api/src/media_analysis.rs) and sends such a page to the
// site reader first. A name matches itself and every name under it
// (www.youtube.com, m.youtube.com), never a name that merely ends the same.
//
// Keep it a plain array of lower-case host names in double quotes: the Core
// reads the brackets below as JSON, and its build fails a test otherwise.
'use strict'

var VG = globalThis.VG || (globalThis.VG = {})

VG.VIDEO_SITES = Object.freeze([
  "youtube.com",
  "youtu.be",
  "vimeo.com",
  "dailymotion.com",
  "twitch.tv",
  "tiktok.com",
  "twitter.com",
  "x.com",
  "facebook.com",
  "instagram.com",
  "reddit.com",
  "soundcloud.com",
  "bilibili.com",
  "rumble.com",
  "odysee.com",
  "bandcamp.com",
  "streamable.com"
])
