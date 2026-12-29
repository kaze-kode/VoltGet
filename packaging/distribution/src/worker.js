// SPDX-License-Identifier: AGPL-3.0-only
// voltget.kazekode.com/{downloads,updates,media-tools}/*: the fallback for what VoltGet publishes on GitHub, read from
// the private bucket voltget-releases. Reads only: there is no way to write to it or to list it from here.
// README.md says how it is tested and deployed.

const KEY = /^(downloads|updates|media-tools)\/[a-zA-Z0-9._/-]+$/;

// A released file never changes under its name, so a browser may keep it. A manifest is asked for again every time.
const cached = (key) => (key.endsWith(".json") || key.startsWith("updates/") ? "no-cache" : "public, max-age=31536000, immutable");

// A refusal is never kept: the file may be uploaded a minute later.
const refuse = (status, text, headers = {}) =>
  new Response(text, { status, headers: { "Cache-Control": "no-store", "X-Content-Type-Options": "nosniff", ...headers } });

/** The part asked for, `null` for one this file does not have. */
function part(header, size) {
  const m = /^bytes=(\d*)-(\d*)$/.exec(header);
  if (!m || (!m[1] && !m[2])) return null;
  const start = m[1] ? Number(m[1]) : Math.max(0, size - Number(m[2]));
  const end = m[1] && m[2] ? Math.min(Number(m[2]), size - 1) : size - 1;
  if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) || start >= size || end < start) return null;
  return { offset: start, length: end - start + 1 };
}

export default {
  async fetch(request, env) {
    const { method } = request;
    if (method !== "GET" && method !== "HEAD") return refuse(405, "Method Not Allowed", { Allow: "GET, HEAD" });

    const key = new URL(request.url).pathname.slice(1);
    if (key.length > 512 || !KEY.test(key) || key.split("/").some((p) => !p || p === "." || p === "..")) return refuse(404, "Not Found");

    try {
      const meta = await env.RELEASES.head(key);
      if (!meta) return refuse(404, "Not Found");

      const modified = meta.uploaded.toUTCString();
      const headers = new Headers({
        "Content-Type": key.endsWith(".json") ? "application/json" : "application/octet-stream",
        "Content-Length": String(meta.size),
        "Accept-Ranges": "bytes",
        ETag: meta.httpEtag,
        "Last-Modified": modified,
        "Cache-Control": cached(key),
        "X-Content-Type-Options": "nosniff",
      });
      if (key.startsWith("downloads/")) headers.set("Content-Disposition", `attachment; filename="${key.split("/").pop()}"`);

      const known = request.headers.get("If-None-Match");
      if (known && known.split(",").some((t) => t.trim().replace(/^W\//, "") === meta.httpEtag || t.trim() === "*")) {
        headers.delete("Content-Length");
        return new Response(null, { status: 304, headers });
      }
      if (method === "HEAD") return new Response(null, { status: 200, headers });

      let range;
      const asked = request.headers.get("Range");
      const only = request.headers.get("If-Range");
      // If-Range naming another version: the whole file, so that nobody joins the parts of two.
      if (asked && (!only || only === meta.httpEtag || only === modified)) {
        range = part(asked, meta.size);
        if (!range) return refuse(416, null, { "Content-Range": `bytes */${meta.size}`, "Accept-Ranges": "bytes" });
        headers.set("Content-Range", `bytes ${range.offset}-${range.offset + range.length - 1}/${meta.size}`);
        headers.set("Content-Length", String(range.length));
      }

      // The very version the headers describe, or none.
      const object = await env.RELEASES.get(key, { ...(range ? { range } : {}), onlyIf: { etagMatches: meta.etag } });
      if (!object) return refuse(404, "Not Found");
      if (!object.body) return refuse(412, "File changed. Retry download.");
      return new Response(object.body, { status: range ? 206 : 200, headers });
    } catch {
      return refuse(503, "Distribution temporarily unavailable", { "Retry-After": "30" });
    }
  },
};
