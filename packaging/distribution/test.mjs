// SPDX-License-Identifier: AGPL-3.0-only
// node test.mjs                        the Worker on this computer, with a bucket of its own (nothing at Cloudflare is used)
// node test.mjs https://voltget.kazekode.com <key>   the same questions about a published file, read only
import { spawn, spawnSync } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const [site, asked] = process.argv.slice(2);
let bad = 0;
const ok = (name, yes, more = "") => { console.log(`${yes ? "ok  " : "FAIL"} ${name}${yes ? "" : "  " + more}`); if (!yes) bad++; };
const sha = (b) => createHash("sha256").update(b).digest("hex");
const run = (args, o = {}) => spawnSync("wrangler", args, { cwd: here, shell: true, encoding: "utf8", ...o });

let base = site, key = asked, body, server, dir;
if (!site) {
  dir = mkdtempSync(join(tmpdir(), "voltget-worker-"));
  body = randomBytes(5 * 1024 * 1024 + 17);
  writeFileSync(join(dir, "a.bin"), body);
  writeFileSync(join(dir, "m.json"), '{"payload":"{}","signature":""}');
  key = "downloads/v0.0.1/a.bin";
  for (const [k, f] of [[key, "a.bin"], ["updates/stable/windows-x86_64.json", "m.json"], ["private/secret.bin", "a.bin"]]) {
    const r = run(["r2", "object", "put", `voltget-releases/${k}`, "--file", `"${join(dir, f)}"`, "--local", "--persist-to", `"${dir}"`]);
    if (r.status !== 0) { console.error(r.stdout, r.stderr); process.exit(2); }
  }
  base = "http://127.0.0.1:8799";
  server = spawn("wrangler", ["dev", "--local", "--port", "8799", "--persist-to", `"${dir}"`, "--show-interactive-dev-session=false"], { cwd: here, shell: true, stdio: "ignore" });
  for (let i = 0; i < 60; i++) { try { await fetch(base); break; } catch { await new Promise((r) => setTimeout(r, 500)); } }
}
const url = `${base}/${key}`;
const get = (h = {}, o = {}) => fetch(o.url ?? url, { headers: { "Accept-Encoding": "identity", ...h }, ...o });
try {
  const head = await get({}, { method: "HEAD" });
  const size = Number(head.headers.get("content-length")), tag = head.headers.get("etag");
  ok("HEAD: 200, size, tag, ranges", head.status === 200 && size > 0 && tag && head.headers.get("accept-ranges") === "bytes", `${head.status}`);
  const all = Buffer.from(await (await get()).arrayBuffer());
  ok("whole file", all.length === size && (!body || sha(all) === sha(body)));
  const n = 8, step = Math.ceil(size / n);
  const parts = await Promise.all([...Array(n)].map(async (_, i) => {
    const r = await get({ Range: `bytes=${i * step}-${Math.min((i + 1) * step, size) - 1}`, "If-Range": tag });
    return r.status === 206 ? Buffer.from(await r.arrayBuffer()) : Buffer.alloc(0);
  }));
  ok("8 parts at once make the same file", sha(Buffer.concat(parts)) === sha(all));
  const stop = new AbortController();
  const cut = await get({}, { signal: stop.signal });
  const first = Buffer.from((await cut.body.getReader().read()).value); stop.abort();
  const rest = await get({ Range: `bytes=${first.length}-`, "If-Range": tag });
  ok("broken off and carried on: the same file", rest.status === 206 && sha(Buffer.concat([first, Buffer.from(await rest.arrayBuffer())])) === sha(all));
  const last = await get({ Range: "bytes=-5" });
  ok("the last 5 bytes", last.status === 206 && last.headers.get("content-range") === `bytes ${size - 5}-${size - 1}/${size}` && (await last.arrayBuffer()).byteLength === 5);
  const changed = await get({ Range: "bytes=10-", "If-Range": '"another"' });
  ok("If-Range of another version: the whole file", changed.status === 200); await changed.body.cancel();
  const beyond = await get({ Range: `bytes=${size}-` });
  ok("a part beyond the end: 416", beyond.status === 416 && beyond.headers.get("content-range") === `bytes */${size}`);
  ok("If-None-Match: 304", (await get({ "If-None-Match": tag })).status === 304);
  ok("a released file may be kept", /immutable/.test(head.headers.get("cache-control")), head.headers.get("cache-control"));
  for (const method of ["POST", "PUT", "DELETE", "PATCH"]) ok(`${method}: 405`, (await get({}, { method })).status === 405);
  for (const p of ["downloads/", "updates/", "media-tools/", "downloads/none.bin", "downloads/../private/secret.bin", "downloads/%2e%2e/private/secret.bin", "downloads//x"]) {
    const r = await get({}, { url: `${base}/${p}` });
    ok(`/${p}: 404, not kept`, r.status === 404 && (site || r.headers.get("cache-control") === "no-store"), `${r.status}`); await r.arrayBuffer();
  }
  if (!site) {
    const m = await get({}, { url: `${base}/updates/stable/windows-x86_64.json` });
    ok("a manifest is always asked for again", m.headers.get("cache-control") === "no-cache" && m.headers.get("content-type") === "application/json");
    ok("nothing outside the three folders", (await get({}, { url: `${base}/private/secret.bin` })).status === 404);
  }
} finally {
  if (server) {
    if (process.platform === "win32") spawnSync("taskkill", ["/pid", String(server.pid), "/t", "/f"]); else server.kill();
    await new Promise((r) => setTimeout(r, 1000));
    rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 500 });
  }
}
console.log(bad ? `${bad} failed` : "all passed");
process.exit(bad ? 1 : 0);
