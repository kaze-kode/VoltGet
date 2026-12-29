# The fallback download server

`https://voltget.kazekode.com/{downloads,updates,media-tools}/*` is answered by the Worker `voltget-distribution` from the
private R2 bucket `voltget-releases`. GitHub Releases is asked first; this is where VoltGet turns when GitHub cannot be
reached. The rest of the domain is the website, on its own host: the Worker never sees it.

| Path | What | Kept by browsers |
| --- | --- | --- |
| `/updates/stable/<system>-<processor>.json` | signed update manifests | never, asked for again each time |
| `/downloads/<tag>/<file>` | installers and packages | for a year: a released file never changes under its name |
| `/media-tools/…` | signed yt-dlp packages and their manifest | the manifest never, the packages for a year |

The Worker answers GET and HEAD, whole files and single ranges. It cannot write, delete or list, and it says 404 for
anything outside the three folders. What makes a file trustworthy is its signature, which VoltGet checks itself
(docs/UPDATER.md): this server is not trusted with that.

## Test

Needs Node 22 or later and Wrangler 4.

```
node test.mjs                                                          # on this computer, with a bucket of its own
node test.mjs https://voltget.kazekode.com downloads/v1.0.0/<file>     # a published file, read only
```

## Deploy

Deploying changes the live server, so it is done by a person who means to, with a token that can do nothing else
(Workers Scripts: Edit, Workers R2 Storage: Edit, Workers Routes: Edit for kazekode.com only).
Give it as `CLOUDFLARE_API_TOKEN` in the shell that deploys. Never write it into a file here.

```
wrangler deploy --dry-run
wrangler deploy
wrangler rollback          # back to the version before
```

`workers_dev` and `preview_urls` are off: the Worker has no second address. The bucket stays private, without an r2.dev
address and without a custom domain.
