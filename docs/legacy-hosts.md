# Legacy media and exporter contracts

DEV-3124 under DEV-3123. Capture date 2026-12-13 UTC. See [media](../server/tests/fixtures/legacy_hosts/media/manifest.json) and [exporter](../server/tests/fixtures/legacy_hosts/exporter/manifest.json) for exact targets, repeated response fields, cache evidence and sibling body filenames. Only an explicit miss without Age supports an origin observation. Even Age zero counts as cached. Unverified includes an uncacheable preflight. A hit cannot demonstrate query semantics.

## Coverage and decisions

The requested interval is [2026-11-13 00:00, 2026-12-13 00:00) UTC. **30-day request and byte totals unavailable** for both hosts. Only the global seven-day _Default sink carries these streams. _Required retains audit events for 400 days. No other project sink appeared. The rolling boundary moved between reads. Dec 6 is partial (late UTC, exact start unavailable), Dec 7–12 are six complete calendar slices with positive rows each. Earlier days including Play shutdown Nov 30 and engine cutover Dec 1 are unavailable. Sampling and within-day gaps cannot be ruled out. All recommendations are provisional.

| UTC Dec | Media rows | Known wire B | Whole starts | Distinct games | Producer timings | p95 seconds | Peak producers | Logged errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
|6 partial|1834|3820722|212|207|168|21.043|2|43|
|7|14646|62109576|5893|5739|5162|24.111|4|738|
|8|12521|79823989|4234|4181|4216|24.990|2|20|
|9|19595|90254147|3998|3974|3973|22.011|2|24|
|10|11385|73802636|4811|4807|4793|19.805|2|16|
|11|10215|106398108|5433|5405|5407|22.231|2|26|
|12|15084|70792419|4906|4872|4811|23.492|2|95|

Media LB recorded 85,280 rows and 487,001,597 known bytes (3,322 absent sizes). Heads plus tails account for 80,828 / 85,280 = 94.8%, close to the earlier overlapping 23,260 / 24,003 = 96.9% snapshot ending Dec 13 21:39. Known object paths outside snakes account for 1,414 requests and 283,942,795 bytes (subtract snakes, scanner and unknown from totals). Social and Play alone account for 264,773,979 B. **Stream public bucket responses** behind the existing URL with cache, conditional, range and CORS semantics intact. Budget an origin hop on misses and measure latency and egress. Redirects move bandwidth off Arena but add a client round trip and change final origin and CORS. Bundling about 4 GB in Arena complicates updates for a small active surface. Prefix totals cannot establish distinct hot objects.

Exporter stderr is event telemetry. No route-level request denominator or bytes, even for GIFs. Terraform disables LB request logging and _Default excludes Cloud Run requests. Across 67,458 events there were 29,487 whole starts (28,983 distinct games across the window), 28,530 animated producer timings, 962 logged errors and 8,479 other events. Zero observed single starts and pool rejects on each covered day. All classified error URLs were unsized whole GIFs, 20 carried engine_url. 19,940 starts had a nonempty engine field. Other query keys had zero observed occurrences in error URLs. Successful starts cannot distinguish sized paths, or establish user parameter frequencies. Preserve **all** shapes below, prioritizing whole GIFs. Quiet avatars, customizations, system routes, ASCII, frame GIFs, sized variants and range/timing options have unknown request traffic. No route is proven unused.

Whole starts approximate cold work including failed lookups, not misses or cold instances. Producer durations use Go duration strings (e.g. 10.584128113s), p50 6.776 s, p95 22.689 s and p99 32.455 s. Intervals exclude queue, fetch and final write. Timings don't establish delivery. No single-frame durations. Observed peaks are lower bounds. Cloud Monitoring counted 221,560 platform 429s across revisions in the requested interval, independent of handler logs. Do not attribute these to pool saturation. Legacy uses one instance, NumCPU workers and backlog 40. Start with four concurrent animated renders across isolated workers, at most 40 queued, coalesce identical misses and cache successful results for seven days. Peak complete-day starts 5,893 / 86,400 = 0.068/s, times 25 s gives 1.71 active at that sustained rate and duration. Measure memory, queue time, cache hits, producer concurrency and both rejection sources before raising limits.

## Media

### Arena host behavior

Unset or empty `MEDIA_HOSTS` selects `media.battlesnake.com`. A comma-separated list replaces it, so `disabled.invalid` moves the branch and `MEDIA_HOSTS=" , "` disables it. This branch has no site pages or sessions. GET and HEAD serve exact catalog filenames after release checks, including conditional requests and single byte ranges. Hidden files get the legacy XML miss without contacting storage.

Other objects stream from `MEDIA_BUCKET_ORIGIN` (default `https://storage.googleapis.com/tf-media`). Direct GCS errors can include the requested key. For both GET and HEAD, Arena replaces upstream 403 and 404 responses with the same legacy 404 used for hidden files (129 bytes on GET, the same advertised length on HEAD). Arena removes whitespace after Cache-Control directive separators to match the CDN's `public,max-age=3600`.

Object keys retain case, repeated slashes and escaping. Queries are discarded. Dot segments and embedded separators are rejected after one decoding pass. Arena deliberately returns a local 404 if `Url` would rewrite the path, including raw `{` and `}`. The current parser preserves a raw `|`. No known `tf-media` keys contain these characters. Only Range, If-None-Match and If-Modified-Since travel upstream.

Bucket GET responses whose declared length exceeds 32 MiB omit `Content-Length` so [Cloud Run](https://docs.cloud.google.com/run/quotas) can stream them (chunked on HTTP/1.1). This includes large 206 responses. The router preserves `Content-Range` and `Accept-Ranges` and keeps `Content-Length` for HEAD and for GET responses at or below the limit. Streamed responses still have a 300 s tf-arena Cloud Run request timeout (checked 2026-12-14), so a slow multi-GB download can be cut off, while clients can still request smaller ranges, each with its own deadline.

The router allows 32 concurrent streams across aliases, returns 503 when full and uses 3 seconds to connect and 30 seconds per read. Each stream queues two slices of up to 16 KiB each. If a send blocks for `MEDIA_SEND_IDLE_SECS` (default 30, must be nonzero), the producer releases its slot and ends the body with a stream error. OPTIONS returns the legacy GET,HEAD preflight. Other methods deliberately return 405 because no legacy goldens exist for them.

### Captured behavior

Infrastructure dfc8fb04c1576b6b0ce97b86a7d0e68412f753b7, gcp/terraform/media.tf. CDN backend bucket tf-media, literal case-sensitive object paths. No application query parser. GCS-specific query overrides untested. GET and HEAD, wildcard Origin and exposed headers, OPTIONS advertises GET,HEAD for 3600 seconds. X-Cache-ID and X-Cache-Hit come from the LB. Snake SVGs return image/svg+xml with public,max-age=3600 and strong quoted validators. HEAD stores the empty digest separately from advertised length. Missing SVG returned 404 application/xml with private, max-age=0, no ETag and [NoSuchKey bytes](../server/tests/fixtures/legacy_hosts/media/missing--svg.txt). OPTIONS returned 200 empty text/html with private, max-age=0 and no validator.

Listing totals include directory markers. 3,374 listed vs 3,375 previously reported. The 107 head and 88 tail records include one marker each. That leaves 106 + 87 SVGs. icons/ has only the marker so HEAD targets that. Other prefix samples are the first non-directory keys. Counts below include all statuses, zeros denote no classified rows. See daily data below for method, status and consumer breakdowns.

|Prefix or key|Records|Stored B|Requests|Known wire B|Sample type|
|---|---:|---:|---:|---:|---|
| assets | 574 | 84665894 | 4 | 2376 | application/pdf |
| board | 21 | 232155 | 0 | 0 | image/svg+xml |
| broadcast | 12 | 376725184 | 1 | 870 | video/mp4 |
| community | 18 | 3976930 | 0 | 0 | image/png |
| docs | 2 | 98772 | 0 | 0 | application/pdf |
| emails | 12 | 562221 | 2 | 249286 | image/png |
| events | 1115 | 3469667899 | 132 | 14055405 | video/mp4 |
| fan-art.png | 1 | 588411 | 0 | 0 | image/png |
| fan-bread.png | 1 | 666974 | 0 | 0 | image/png |
| fan-cake.png | 1 | 799011 | 0 | 0 | image/png |
| favicon.ico | 1 | 41662 | 179 | 4837834 | image/x-icon |
| icons | 1 | 0 | 0 | 0 | application/octet-stream |
| logo.jpg | 1 | 369376 | 0 | 0 | image/jpeg |
| misc | 4 | 592651 | 0 | 0 | image/jpeg |
| partners | 81 | 2270314 | 1 | 21848 | image/png |
| play | 1084 | 82851971 | 244 | 76443768 | image/png |
| public | 2 | 8778982 | 2 | 1197 | application/pdf |
| snakes/ marker | 1 | 0 | 0 | 0 | — |
| snakes/heads | 107 | 169775 | 44622 | 59524295 | image/svg+xml |
| snakes/tails | 88 | 115220 | 36206 | 43978361 | image/svg+xml |
| social | 12 | 4026906 | 849 | 188330211 | image/png |
| team | 46 | 7493246 | 0 | 0 | image/png |
| tech-tags | 189 | 863500 | 0 | 0 | image/svg+xml |
| scanner | 0 | 0 | 833 | 291120 | — |
| unknown | 0 | 0 | 2205 | 99265026 | — |

## Exporter

Arena uses the engine host list rules for `EXPORTER_HOSTS`. Unset or `""` selects `exporter.battlesnake.com`, `" , "` disables dispatch and `disabled.invalid` replaces the real host.

Arena keys cached animations by the requested path, resolved game ID, dimensions, parsed range and effective delays. It clamps the end turn only on a cache miss, after render admission. This keeps cache hits independent of frame storage. For a game ending on turn 22, `frames=0-22` and `frames=0-9999` produce the same GIF but occupy separate cache entries.

Arena keeps the seven-day public cache and path-only ETag for successful avatars and customizations. Non-2xx art responses use `Cache-Control: no-store` and omit the ETag because release gating makes errors time-dependent. A cached error could hide newly released art for a week. The `--exporter-art` diff requires this deviation from legacy headers.

Source c902da8fef7c6dfe489dd86127eaa22a651c134b differs from deployed /version 1.2.20 only by a funding file relative to that tag. GET routes in http/server.go NewServer dispatch to http/handlers.go. No exporter CORS middleware. System routes bypass withCaching. Other handlers get public, max-age=86400 by default (CACHE_CONTROL_MAX_AGE_SECONDS overrides), plus a strong quoted lowercase MD5 of APP_VERSION (fallback 0.0.0), slash and URL.Path including its leading slash. Observed max-age 604800. Terraform exporter.tf uses a path-only CDN key. A hit can mask a different query for seven days. Handler errors also inherit the wrapper, so dedicated invalid paths matter even for 400/404/500 depending on effective CDN policy. Preserve deterministic path errors, use no-store on transient or query-dependent failures and surface that difference during review. The GIF pool runs outside withCaching and rejects with empty 429. Observed HTML 429s with body `Rate exceeded.` have neither validator nor Cache-Control. Their cause is unattributed.

| GET shape | Handler | Inputs and source behavior |
|---|---|---|
| / and /version | handleVersion | APP_VERSION or unknown, single line |
| /healthz/alive and /healthz/ready | handleAlive and handleReady | plain text |
| /robots.txt | inline | disallow all |
| /avatars/* | handleAvatar | path settings then dimensions.svg or .png |
| /customizations/:type/:name.:ext | handleCustomization | head or tail SVG, color and flipped |
| /games/:game/gif | handleGIFGame | animated image/gif |
| /games/:game/:size.gif | handleGIFGameDimensions | sized animation |
| /games/:game/frames/:frame/gif | handleGIFFrame | single image |
| /games/:game/frames/:frame/:size.gif | handleGIFFrameDimensions | sized single |
| /games/:game/frames/:frame.txt and /games/:game/frames/:frame/ascii | handleASCIIFrame | integer frame, text |

Avatar reAvatarParams accepts repeated key:value/ segments (lowercase letters and hyphens, 1–32, values alphanumeric, hyphen or #, 0–32), 2–4 decimal digits per dimension and a wildcard separator before the lowercase extension. Empty values ignored. Only head, tail and color supported. render/avatar.go requires width ≥ twice height, so the requested square examples exercise errors. Wide cases use 384×128. The first two catalog_layers head files beach-puffin-special and cosmic-horror-special have painted child classes with #e84600 and #ff7900 respectively, distinct from inherited #12ABEF when the board wraps inner markup at 100×100. Root-only colors or cutouts do not qualify. media/api.go caches upstream art six hours. Customization names use the same value alphabet, length 1–32. Color defaults black or six hex digits with optional encoded %23. Any nonempty flipped including 0 flips heads and suppresses default tail flipping. Color validation precedes lookup. Invalid type or extension yields 400 `bad request`, invalid color 400 `color parameter should have the format #FFFFFF`, missing art maps to 404.

All game routes support engine_url. Only animations read frames=start-end inclusive, frameDelay and final loopDelay (8 and 200 centiseconds by default). A split other than two pieces falls back to full range. Failed integer parsing in a pair writes 400 but falls through. engine/api.go fetches frames using the resolved game ID. Size is board dimensions × allowed pixels per square plus four, e.g. 114x114 at 10. Invalid size fails before lookup.

At 23:00 UTC engine GET /games/{id} and /frames?offset=0&limit=2 confirmed two complete 11×11 games. A second page-size-100 read verified Count equals Frames length and contiguous Turn 0 through LastFrame.Turn. Native 04e473b4-a40b-4c59-9c90-3557bc889db1 from scripts/clip-evidence-windows.json has Source arena, created Dec 12 08:06 UTC, 23 frames. Play addedb91-93ef-4889-a936-d0caef728a8c from CAPTURE_ADDEDB91 resolved to 0c46ed3e-7de8-4d51-94f6-2eefdb764ab3, 78 frames. Keep the Play UUID on requests. The missing-game UUID ending 3124 returned engine 404. Counts and timing cannot establish pixel identity.

## Replay

Run from repository root. Bootstrap needs a private listing and preflighted game IDs. The matrix targets the two 11×11 games above. Normal replay has no cloud dependency.

```sh
G=server/tests/fixtures/legacy_hosts
python3 -m unittest discover -s scripts/tests -v
python3 scripts/capture-legacy-hosts.py check "$G"
python3 scripts/capture-legacy-hosts.py capture --from "$G" --out /tmp/legacy-prod
python3 scripts/capture-legacy-hosts.py capture --from "$G" --host media.battlesnake.com --resolve media.battlesnake.com:443:192.0.2.1 --insecure --out /tmp/legacy-pin
python3 scripts/capture-legacy-hosts.py capture --from "$G" --host exporter.battlesnake.com --base-url http://localhost:3000 --out /tmp/legacy-local
python3 scripts/capture-legacy-hosts.py diff "$G" /tmp/legacy-local --host exporter.battlesnake.com
```

Replace the documentation IP. As in [engine host](engine-host.md), drop --insecure once certificates match. Pin changes socket only. Base URL controls destination and verified TLS name. Insecure runs use logical SNI. Host always stays logical. Add --include-gifs on both sides only when authorized. One writer, same output for explicit resume. A private /tmp/arena-DEV-3124-UID/attempts.json reserves paths before sending, including errors and timeouts. Ten render-capable paths plus the two preflighted failures maximum. Never remove reservations to retry production. Stop on throttling. Query changes cannot bust this cache.

All original GIF paths are spent. Replay skips incomplete attempts. Direct production captures stamp completed exporter slots `prod`, including unlabeled successes on resume. Pinned and base URL captures remain unlabeled until separately verified. Only promotion from a verified build can establish the local commit.

The offline tests exercise local HTTP resume, the TLS guard, GIF reservations and truncation, incomplete coverage and diff failures. `check` exits nonzero for any incomplete non-GIF case. Every GIF slot requires exactly one complete observation with valid provenance. Failed attempts still undergo fixture validation.

Diff requires exact status, request, type, encoding, Cache-Control, Location, Vary, CORS, HEAD length and retained bytes. Successful version text may vary. Validators must retain presence and strength, with wrapped MD5 shape. GIF playback metadata must match. Wire hash changes for GIFs, version changes, validator values, CDN diagnostics and incidental headers report drift. Scope future recursive fixture readers carefully since these manifests include GIF metadata.

## Observations and gaps

**All 41 non-GIF cases are complete.** Each of these production observations was a cache miss without Age. The square avatar cases returned 400. All three wide avatars returned SVG and PNG. The accent SVGs have literal `fill="12ABEF"` without a leading hash. The copyright year can affect byte comparisons. The default SVG includes tab-only lines 5 and 13 from the empty tail and head template slots. Preserve those bytes despite whitespace warnings. For each game, the two frame-zero ASCII routes returned identical 182-byte boards.

**Customization SVG bytes.** All eight successful customization captures match byte for byte. Outside those captures, Arena keeps the catalog's whitespace and namespace declarations when it adds color and mirroring. Go's XML encoder rewrites them. This affects 20 distinct files in the current catalog, with some files in both of the first two groups.

- Go escapes tabs in text and attribute values as `&#x9;` and normalizes whitespace between attributes. Affected heads are `bonhomme`, `earmuffs`, `gamer`, `nr-rocket`, `rudolph`, `scarf`, `ski`, `snow-worm`, `tiger-king` and `turtle`. Affected tails are `bonhomme`, `flake`, `hydra`, `ice-skate`, `mlh-gene`, `nr-booster` and `present`.
- Arena preserves the original `xmlns:xlink` binding on head `turtle` and tails `mlh-gene`, `nr-booster` and `pirate-special`. This avoids Go's generated `_xmlns` prefix.
- Arena retains CRLF line endings in head `replit-mark` and tail `replit-notmark`. Go converts them to LF.

**All eight playback slots and both errors are complete.** Loop 0 means infinite repetition. Single frames have no loop extension. Only playback metadata and wire fingerprints are retained for GIFs.

Each run stopped on throttling, including with 20 seconds between requests. The ten render-capable reservations covered eight primary paths and two successful native frame replacements (turn 1 unsized and turn 0 at 224×224). The two error paths were reserved separately. All twelve paths are spent. The six 429s returned `Rate exceeded.` without Cache-Control or ETag. The Go pool rejection happens outside withCaching and writes an empty 429, so these responses cannot be attributed to that pool.

The manifest retains both native frame throttles because their replacements depend on them. Four local observations replace the other throttles in place. No production exporter requests were made for DEV-3137. A previous throttle cannot prove the CDN path is still fresh.

### Exporter verification on 2026-12-14 UTC

Built the unmodified BattlesnakeOfficial/exporter Dockerfile at tag 1.2.20, commit `71bed8aa690e2afc3919598eed2ffe9fdf66ad50`, using Buildx with APP_VERSION=1.2.20. Build digest and loaded image ID were both `sha256:5deb29854f4eca08bf86177d23760c0affd33483eab56bd38830928a2a93de75` (linux/arm64, Inkscape 1.1 c68e22c387). Production architecture is unknown. Ran with PORT=8000 and CACHE_CONTROL_MAX_AGE_SECONDS=604800, bound to 127.0.0.1:18080 with public engine and media dependencies. Local /version matched the production bytes.

Replayed the original exporter manifest with `capture --from "$G" --host exporter.battlesnake.com --base-url http://127.0.0.1:18080 --include-gifs` into fresh scratch. Six incomplete attempts were skipped. Exporter diff with GIFs enabled passed for all 47 complete IDs. Requests, status, HTTP policy, ETags (including absence), sizes and digests matched. Only alt-svc, date, server, via, x-cache-hit and x-cache-id differed on every pair.

All nine controls below had exactly one production X-Cache-Hit of miss and no Age. Values apply to both responses. GIF comparison requires equal dimensions, frame count, ordered delays in centiseconds and loop value. Playback parity cannot establish depicted turns. Body comparisons used untrimmed bytes.

| Production control | Status | Matching playback or exact bytes and SHA-256 |
|---|---:|---|
| ascii--bad-frame | 400 | 43 bytes, `64bbc3c85c581381744bef697d2ddf62af2ffbea49def903797cbcfb75ca69f8` |
| custom--head--plain | 200 | 3296 bytes, `7ab9fae6c31211068f99d0bc06f8d80e2f5a6ad56de433856c82578ace29d7d7` |
| gif--missing-game | 404 | 18 bytes, `772e32615a6574c3720fe0dc1a853b307d91d67a637f99b5f59b3c2d3fcd65b3` |
| native--ascii | 200 | 182 bytes, `85a3429dba9e3f0977f7cdb3bc47af9af4aa9404e943ebbcc4db01be086b6b25` |
| native--frame--replacement | 200 | 224×224, 1 frame, 0 cs, loop absent |
| native--frame-sized--replacement | 200 | 224×224, 1 frame, 0 cs, loop absent |
| native--whole-sized | 200 | 114×114, 23 frames, 8 cs × 22, then 200 cs, loop 0 |
| play--frame-sized | 200 | 114×114, 1 frame, 0 cs, loop absent |
| play--whole | 200 | 224×224, 78 frames, 8 cs × 77, then 200 cs, loop 0 |

Additional checks grouped by response Content-Type across all 47 pairs, including the controls above.

- 28 text/plain pairs were byte-identical. Compared `ascii--bad-frame`, `ascii--missing-game`, `avatar--accent1--png`, `avatar--accent1--svg`, `avatar--accent2--png`, `avatar--accent2--svg`, `avatar--bad-color`, `avatar--bad-dimensions`, `avatar--bad-ext`, `avatar--bad-key`, `avatar--default--png`, `avatar--default--svg`, `avatar--unknown-head`, `custom--bad-color`, `custom--bad-ext`, `custom--bad-type`, `custom--unknown`, `gif--missing-game`, `native--ascii`, `native--txt`, `play--ascii`, `play--txt`, `system--alive`, `system--ready`, `system--robots`, `system--root`, `system--unknown`, `system--version`.
- 11 image/svg+xml pairs were byte-identical. Compared `custom--head--both`, `custom--head--color`, `custom--head--flipped`, `custom--head--plain`, `custom--tail--both`, `custom--tail--color`, `custom--tail--flipped`, `custom--tail--plain`, `wide--accent1--svg`, `wide--accent2--svg`, `wide--default--svg`.
- 3 image/png pairs were each 384×128 with zero differing decoded RGBA pixels in Pillow, including alpha. Compared `wide--accent1--png`, `wide--accent2--png`, `wide--default--png`.

After verification, the same running image served only the four unresolved matrix requests through the serial collector with fresh state, logical Host and original Play UUID. The bad-size response matched the predicted 400 body exactly, `Invalid dimensions: "bad" not of the format <WIDTH>x<HEIGHT>.` Local rows retain absent CDN headers and unverified cache state. Staged rows and error bytes matched the scratch captures.

- `local-exporter@71bed8aa690e2afc3919598eed2ffe9fdf66ad50` covers `gif--bad-size`, `native--whole`, `play--frame`, `play--whole-sized`.
- `prod` covers `gif--missing-game`, `native--frame--replacement`, `native--frame-sized--replacement`, `native--whole-sized`, `play--frame-sized`, `play--whole`.

| Case | Status | Content-Type | Cache-Control | ETag | Exact body, playback or gap |
|---|---:|---|---|---|---|
| ascii--bad-frame | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "7c0b4c28a2649a980046f3aa7b9018d8" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/ascii--bad-frame.txt) |
| ascii--missing-game | 404 | text/plain; charset=utf-8 | public, max-age=604800 | "96171034028af2c695b9a4477971da50" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/ascii--missing-game.txt) |
| avatar--accent1--png | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "8e3b62d57d061bd1cab926f43a691fe3" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/avatar--accent1--png.txt) |
| avatar--accent1--svg | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "5ca32c5b7f7adfe492f649d5e089eaff" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/avatar--accent1--svg.txt) |
| avatar--accent2--png | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "1580591bd1fed8a8fe2bff1f9859197b" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/avatar--accent2--png.txt) |
| avatar--accent2--svg | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "0fc2d1b33eeb6b0549127a647d22c3a6" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/avatar--accent2--svg.txt) |
| avatar--bad-color | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "d2a0e14f756922e993e099dad20b7a13" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/avatar--bad-color.txt) |
| avatar--bad-dimensions | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "df69e2a54a740c260bce9de915c47e66" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/avatar--bad-dimensions.txt) |
| avatar--bad-ext | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "7fa5ce3744a40da6e2ee5b754f470638" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/avatar--bad-ext.txt) |
| avatar--bad-key | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "79f878b4067c55f8229a5720ad46e2bb" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/avatar--bad-key.txt) |
| avatar--default--png | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "5ea8872889eb5d7e5323c5e2f6675491" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/avatar--default--png.txt) |
| avatar--default--svg | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "717d500b5f92ac49cbe87a9bf91364d8" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/avatar--default--svg.txt) |
| avatar--unknown-head | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "6f7ca78a35e509af75c08a0ff9793c69" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/avatar--unknown-head.txt) |
| custom--bad-color | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "3e96983e94e95a2808ed7cf2bee0fb51" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/custom--bad-color.txt) |
| custom--bad-ext | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "84b9e817cc0ebdd134666b81a108344f" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/custom--bad-ext.txt) |
| custom--bad-type | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "57ffd1ef756815b382ab221034d1a422" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/custom--bad-type.txt) |
| custom--head--both | 200 | image/svg+xml | public, max-age=604800 | "5d0603cd6e704a7e5924513828fdc51c" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/custom--head--both.svg) |
| custom--head--color | 200 | image/svg+xml | public, max-age=604800 | "dacfde979c128254bb6f92d92515ac4e" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/custom--head--color.svg) |
| custom--head--flipped | 200 | image/svg+xml | public, max-age=604800 | "376342035e7fb5f665744c4c79693c42" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/custom--head--flipped.svg) |
| custom--head--plain | 200 | image/svg+xml | public, max-age=604800 | "ae18fae4d872390ea97654e63967a19e" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/custom--head--plain.svg) |
| custom--tail--both | 200 | image/svg+xml | public, max-age=604800 | "515bb76c3408e380a89548111d676ee1" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/custom--tail--both.svg) |
| custom--tail--color | 200 | image/svg+xml | public, max-age=604800 | "bcf2d47aee6273ea7ce876411cc77928" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/custom--tail--color.svg) |
| custom--tail--flipped | 200 | image/svg+xml | public, max-age=604800 | "bfcb149748b9646a43ad77363d431b55" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/custom--tail--flipped.svg) |
| custom--tail--plain | 200 | image/svg+xml | public, max-age=604800 | "a69a009cb927cef27bb29dc934a756f3" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/custom--tail--plain.svg) |
| custom--unknown | 404 | text/plain; charset=utf-8 | public, max-age=604800 | "b71510f71eb600342222e7344fc1f528" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/custom--unknown.txt) |
| gif--bad-size | 400 | text/plain; charset=utf-8 | public, max-age=604800 | "54258834acad903e9e3d85fd520a8882" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/gif--bad-size.txt) |
| gif--missing-game | 404 | text/plain; charset=utf-8 | public, max-age=604800 | "d36f9bd0bb45141b4ecf03376dd75c67" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/gif--missing-game.txt) |
| native--ascii | 200 | text/plain; charset=utf-8 | public, max-age=604800 | "24fca7956be272a4b30a4af4b43b7454" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/native--ascii.txt) |
| native--frame | 429 | text/html | — | — | [bytes](../server/tests/fixtures/legacy_hosts/exporter/native--frame.txt) (unexpected status 429) |
| native--frame--replacement | 200 | image/gif | public, max-age=604800 | "a60a1e159eb3dbc978c892d968ae68ca" | 224×224, 1 frame, 0 cs, loop absent |
| native--frame-sized | 429 | text/html | — | — | [bytes](../server/tests/fixtures/legacy_hosts/exporter/native--frame-sized.txt) (unexpected status 429) |
| native--frame-sized--replacement | 200 | image/gif | public, max-age=604800 | "9133723c5bb57f5eafed07eaf3d07b83" | 224×224, 1 frame, 0 cs, loop absent |
| native--txt | 200 | text/plain; charset=utf-8 | public, max-age=604800 | "9a6a04b99368c76656de463cb4233da4" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/native--txt.txt) |
| native--whole | 200 | image/gif | public, max-age=604800 | "a4609ae7267e7d4163da29f42cdd8127" | 224×224, 23 frames, 8 cs × 22, then 200 cs, loop 0 |
| native--whole-sized | 200 | image/gif | public, max-age=604800 | "246fca2f4035168e78106031a2de288a" | 114×114, 23 frames, 8 cs × 22, then 200 cs, loop 0 |
| play--ascii | 200 | text/plain; charset=utf-8 | public, max-age=604800 | "d7f6c3c4064cfb893fc2e69c9cb632b8" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/play--ascii.txt) |
| play--frame | 200 | image/gif | public, max-age=604800 | "f47ed56a49c4d8cd775692de2e0a449e" | 224×224, 1 frame, 0 cs, loop absent |
| play--frame-sized | 200 | image/gif | public, max-age=604800 | "6a34d273cc08e2488747d5a9c0be078c" | 114×114, 1 frame, 0 cs, loop absent |
| play--txt | 200 | text/plain; charset=utf-8 | public, max-age=604800 | "c49b24c4512535277e1d65083738dfbc" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/play--txt.txt) |
| play--whole | 200 | image/gif | public, max-age=604800 | "fd2dab157a30ad950d5c71938d25927c" | 224×224, 78 frames, 8 cs × 77, then 200 cs, loop 0 |
| play--whole-sized | 200 | image/gif | public, max-age=604800 | "bb0caf98f64193389e343b52e32a5520" | 114×114, 78 frames, 8 cs × 77, then 200 cs, loop 0 |
| system--alive | 200 | text/plain; charset=utf-8 | — | — | [bytes](../server/tests/fixtures/legacy_hosts/exporter/system--alive.txt) |
| system--ready | 200 | text/plain; charset=utf-8 | — | — | [bytes](../server/tests/fixtures/legacy_hosts/exporter/system--ready.txt) |
| system--robots | 200 | text/plain; charset=utf-8 | — | — | [bytes](../server/tests/fixtures/legacy_hosts/exporter/system--robots.txt) |
| system--root | 200 | text/plain; charset=utf-8 | — | — | [bytes](../server/tests/fixtures/legacy_hosts/exporter/system--root.txt) |
| system--unknown | 404 | text/plain; charset=utf-8 | — | — | [bytes](../server/tests/fixtures/legacy_hosts/exporter/system--unknown.txt) |
| system--version | 200 | text/plain; charset=utf-8 | — | — | [bytes](../server/tests/fixtures/legacy_hosts/exporter/system--version.txt) |
| wide--accent1--png | 200 | image/png | public, max-age=604800 | "01d81530c9aaa82cf9b2e0316591189a" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/wide--accent1--png.png) |
| wide--accent1--svg | 200 | image/svg+xml | public, max-age=604800 | "8fb90bccc5b68f1ff402b13aed1bc626" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/wide--accent1--svg.svg) |
| wide--accent2--png | 200 | image/png | public, max-age=604800 | "53d2a0b20897ed7a699b460fa79ee576" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/wide--accent2--png.png) |
| wide--accent2--svg | 200 | image/svg+xml | public, max-age=604800 | "e57bafc317a1f0ea6842997d5897fdec" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/wide--accent2--svg.svg) |
| wide--default--png | 200 | image/png | public, max-age=604800 | "e278e4fd260a7233f7937109634819ab" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/wide--default--png.png) |
| wide--default--svg | 200 | image/svg+xml | public, max-age=604800 | "60f440735b415b75f4b16e7f6ac0f35c" | [bytes](../server/tests/fixtures/legacy_hosts/exporter/wide--default--svg.svg) |

## Reproduction and daily rollups

Use a private scratch directory. Save the shell filter below as read and the Python block as agg.py. These reads used one ascending batch per source over the full requested interval without a limit. Shorter daily batches work for additive counts. Recompute window distinct games and quantiles from the full stream, never by summing daily values. Absence of a daily key means no positive control, not a measured zero. For a present day omitted counters are zero observed. The first bare quoted search found textPayload. No independent structured control established JSON coverage. HTTP fields on media rows and parseable duration strings on producer events provide positive controls. Aggregate unknown methods before sharing. Referrer BS includes other Battlesnake pages. UA matching is heuristic, Battlesnake is a CLI candidate, bot includes unidentified unfurlers. All exporter consumer groups describe logged errors only. Monitoring query below sums aligned daily 429 counts separately.

```sh
gcloud logging sinks list --project=battlesnake-production
gcloud logging sinks describe _Default --format='json(exclusions)'
gcloud logging buckets list --location=global
gcloud storage ls -r -l 'gs://tf-media/**' > list
gcloud logging read 'resource.type="cloud_run_revision" AND resource.labels.service_name="tf-exporter" AND timestamp>="2026-12-12T00:00:00Z" AND timestamp<"2026-12-13T00:00:00Z" AND ("rendering gif for game" OR "GIF render complete")' --format=json --limit=3
```

```bash
#!/bin/bash
f='resource.type="cloud_run_revision" AND resource.labels.service_name="tf-exporter" AND resource.labels.location="us-west1"'
if [ "$1" = media ]; then f='resource.type="http_load_balancer" AND resource.labels.forwarding_rule_name="tf-media"'; fi
gcloud logging read "$f AND timestamp>=\"2026-11-13T00:00:00Z\" AND timestamp<\"2026-12-13T00:00:00Z\"" --project=battlesnake-production --format=json --order=asc
```

```bash
set -eo pipefail
for s in exporter media; do bash read "$s" | python3 agg.py "$s" > "$s.json"; done
```

```python
import sys, json, re, math
from datetime import datetime
from collections import Counter, defaultdict
from urllib.parse import urlsplit, parse_qs
from typing import Iterable


def aggregate(source: str, rows: Iterable[dict]) -> dict:
    out = defaultdict(Counter)
    games = defaultdict(set)
    times = defaultdict(list)
    sweep = defaultdict(list)
    for r in rows:
        t = r["timestamp"]
        day = t[:10]
        h = r.get("httpRequest", {})
        p = r.get("jsonPayload", {})
        s = r.get("textPayload", p.get("message", p.get("msg", "")))

        def field(k):
            m = re.search(r"\b" + k + r'[=:]"?([^\s"\]]*)', s)
            return str(p.get(k, p.get("httpRequest", {}).get(k, m[1] if m else "")))

        for d in (day, "all"):
            c = out[d]
            c["rows"] += 1
            if source == "exporter":
                if "rendering gif for game" in s or "exporting frame" in s:
                    m = re.search(r"exporting frame ([^: ]+)", s)
                    c["single" if m else "whole"] += 1
                    games[d].add(m[1] if m else field("game"))
                    c["engine set"] += bool(field("engine_url"))
                    continue
                if "GIF render complete" in s:
                    v = field("duration")
                    sec = sum(
                        float(n)
                        * {"m": 60, "s": 1, "ms": 0.001, "µs": 1e-6, "ns": 1e-9}[u]
                        for n, u in re.findall(r"([\d.]+)(ms|µs|ns|m|s)", v)
                    )
                    if not sec:
                        raise ValueError("duration")
                    times[d].append(sec)
                    end = datetime.fromisoformat(t).timestamp()
                    if d != "all":
                        start = end - sec
                        while start < end:
                            stop = min(end, (start // 86400 + 1) * 86400)
                            sweep[
                                datetime.utcfromtimestamp(start).date().isoformat()
                            ] += [(start, 1), (stop, -1)]
                            start = stop
                    continue
                if "No worker available" in s:
                    c["reject"] += 1
                elif "unable to process request" in s:
                    c["errors"] += 1
                else:
                    c["other"] += 1
                    continue
            u = urlsplit(h.get("requestUrl") or field("url"))
            path = u.path.strip("/")
            if source == "media":
                key = next(
                    (
                        k
                        for k in "snakes/heads snakes/tails assets board broadcast community docs emails events icons misc partners play public social team tech-tags fan-art.png fan-bread.png fan-cake.png favicon.ico logo.jpg".split()
                        if path == k or path.startswith(k + "/")
                    ),
                    (
                        "scanner"
                        if re.search(r"\.env|\.git/|wp-|\.php", path)
                        else "unknown"
                    ),
                )
            else:
                key = next(
                    (
                        k
                        for k, x in zip(
                            "avatar custom frame sized-frame gif sized txt ascii".split(),
                            [
                                "avatars/",
                                "customizations/",
                                "games/[^/]+/frames/[^/]+/gif",
                                "games/[^/]+/frames/[^/]+/.*gif",
                                "games/[^/]+/gif",
                                "games/[^/]+/[^/]+.gif",
                                "games/.+txt",
                                "games/.+ascii",
                            ],
                        )
                        if re.match(x, path)
                    ),
                    "unknown",
                )
            c[key] += 1
            if source == "media":
                c[key + " B"] += int(h.get("responseSize", 0))
                c["no bytes"] += "responseSize" not in h
                method = h.get("requestMethod", "?")
                c[method if method in ("GET","HEAD","OPTIONS","POST","PROPFIND","CONNECT","?") else "other method"] += 1
                c[str(h.get("status"))] += 1
            for k in parse_qs(u.query, keep_blank_values=True).keys() & set(
                "color flipped frames frameDelay loopDelay engine_url generation alt".split()
            ):
                c["?" + k] += 1
            ref = urlsplit(h.get("referer") or field("referrer")).hostname or ""
            c[
                "ref "
                + (
                    "absent"
                    if not ref
                    else (
                        ref.split(".")[0]
                        if ref in ("board.battlesnake.com", "arena.battlesnake.com")
                        else "BS" if ref.endswith("battlesnake.com") else "external"
                    )
                )
            ] += 1
            ua = (
                h.get("userAgent") or s.partition("userAgent:")[2] or field("userAgent")
            )
            c[
                "ua "
                + next(
                    (
                        k
                        for k in [
                            "Battlesnake",
                            "Discord",
                            "Slack",
                            "Twitter",
                            "bot",
                            "Firefox",
                            "Edge",
                            "Chrome",
                            "Safari",
                        ]
                        if k.lower() in ua.lower()
                    ),
                    "other",
                )
            ] += 1
    for d, c in out.items():
        if source == "exporter":
            a = sorted(times[d])
            c.update(games=len(games[d]), timings=len(a))
            if a:
                for q in (50, 95, 99):
                    c["p" + str(q)] = round(a[math.ceil(len(a) * q / 100) - 1], 3)
            n = 0
            for _, delta in sorted(sweep[d]):
                n += delta
                c["peak"] = max(n, c["peak"])
    return out


if __name__ == "__main__":
    print(json.dumps(aggregate(sys.argv[1], json.load(sys.stdin)), sort_keys=True))
```

```python
import subprocess,json,urllib.request,urllib.parse
q={'filter':'metric.type="run.googleapis.com/request_count" AND resource.labels.service_name="tf-exporter" AND resource.labels.location="us-west1" AND metric.labels.response_code="429"','interval.startTime':'2026-11-13T00:00:00Z','interval.endTime':'2026-12-13T00:00:00Z','aggregation.alignmentPeriod':'86400s','aggregation.perSeriesAligner':'ALIGN_SUM'}
r=urllib.request.Request('https://monitoring.googleapis.com/v3/projects/battlesnake-production/timeSeries?'+urllib.parse.urlencode(q),headers={'Authorization':'Bearer '+subprocess.check_output(['gcloud','auth','print-access-token'],text=True).strip()})
a=json.load(urllib.request.urlopen(r));print(len(a.get('timeSeries',[])),sum(int(p['value']['int64Value']) for s in a.get('timeSeries',[]) for p in s['points']),bool(a.get('nextPageToken')))
```

### media

```json
{
  "2026-12-06": {
    "200": 1443,
    "206": 7,
    "304": 353,
    "400": 1,
    "404": 1,
    "GET": 1819,
    "HEAD": 14,
    "None": 29,
    "POST": 1,
    "favicon.ico": 1,
    "favicon.ico B": 42504,
    "no bytes": 71,
    "ref absent": 27,
    "ref arena": 271,
    "ref board": 391,
    "ref external": 1145,
    "rows": 1834,
    "scanner": 1,
    "scanner B": 598,
    "snakes/heads": 1033,
    "snakes/heads B": 1487993,
    "snakes/tails": 791,
    "snakes/tails B": 1011401,
    "social": 6,
    "social B": 1181990,
    "ua Chrome": 1454,
    "ua Firefox": 10,
    "ua Safari": 6,
    "ua other": 364,
    "unknown": 2,
    "unknown B": 96236
  },
  "2026-12-07": {
    "200": 10556,
    "206": 634,
    "304": 2487,
    "400": 16,
    "404": 772,
    "GET": 14132,
    "HEAD": 498,
    "None": 181,
    "OPTIONS": 1,
    "POST": 15,
    "assets": 2,
    "assets B": 1197,
    "events": 9,
    "events B": 1432333,
    "favicon.ico": 22,
    "favicon.ico B": 563763,
    "no bytes": 443,
    "play": 25,
    "play B": 10827564,
    "public": 2,
    "public B": 1197,
    "ref BS": 20,
    "ref absent": 2835,
    "ref arena": 2630,
    "ref board": 6191,
    "ref external": 2970,
    "rows": 14646,
    "scanner": 125,
    "scanner B": 73355,
    "snakes/heads": 7798,
    "snakes/heads B": 10839065,
    "snakes/tails": 6214,
    "snakes/tails B": 8107278,
    "social": 63,
    "social B": 13563634,
    "ua Chrome": 8233,
    "ua Edge": 1,
    "ua Firefox": 166,
    "ua Safari": 200,
    "ua bot": 84,
    "ua other": 5962,
    "unknown": 386,
    "unknown B": 16700190
  },
  "2026-12-08": {
    "200": 8866,
    "206": 119,
    "304": 2388,
    "400": 13,
    "404": 799,
    "405": 2,
    "?": 1,
    "CONNECT": 2,
    "GET": 12332,
    "HEAD": 174,
    "None": 334,
    "POST": 11,
    "emails": 1,
    "emails B": 248761,
    "events": 23,
    "events B": 1681615,
    "favicon.ico": 35,
    "favicon.ico B": 990070,
    "no bytes": 505,
    "other method": 1,
    "play": 18,
    "play B": 6312295,
    "ref BS": 16,
    "ref absent": 2033,
    "ref arena": 2476,
    "ref board": 4360,
    "ref external": 3636,
    "rows": 12521,
    "scanner": 348,
    "scanner B": 99635,
    "snakes/heads": 6241,
    "snakes/heads B": 8499681,
    "snakes/tails": 5177,
    "snakes/tails B": 6253892,
    "social": 153,
    "social B": 36695860,
    "ua Chrome": 6762,
    "ua Firefox": 587,
    "ua Safari": 452,
    "ua bot": 228,
    "ua other": 4492,
    "unknown": 525,
    "unknown B": 19042180
  },
  "2026-12-09": {
    "200": 16154,
    "206": 113,
    "304": 2663,
    "400": 12,
    "404": 80,
    "502": 1,
    "GET": 19320,
    "HEAD": 260,
    "None": 572,
    "OPTIONS": 2,
    "POST": 11,
    "emails": 1,
    "emails B": 525,
    "events": 4,
    "events B": 212545,
    "favicon.ico": 30,
    "favicon.ico B": 776863,
    "no bytes": 865,
    "other method": 2,
    "play": 23,
    "play B": 12159813,
    "ref BS": 7,
    "ref absent": 1123,
    "ref arena": 3399,
    "ref board": 5300,
    "ref external": 9766,
    "rows": 19595,
    "scanner": 14,
    "scanner B": 8497,
    "snakes/heads": 10760,
    "snakes/heads B": 15283227,
    "snakes/tails": 8460,
    "snakes/tails B": 10609313,
    "social": 191,
    "social B": 41592990,
    "ua Chrome": 13471,
    "ua Discord": 1,
    "ua Firefox": 493,
    "ua Safari": 266,
    "ua Slack": 2,
    "ua bot": 192,
    "ua other": 5170,
    "unknown": 112,
    "unknown B": 9610374
  },
  "2026-12-10": {
    "200": 8617,
    "206": 90,
    "304": 2190,
    "400": 61,
    "404": 178,
    "502": 1,
    "?": 28,
    "GET": 11180,
    "HEAD": 144,
    "None": 248,
    "OPTIONS": 8,
    "POST": 18,
    "events": 6,
    "events B": 634866,
    "favicon.ico": 36,
    "favicon.ico B": 951266,
    "no bytes": 373,
    "other method": 7,
    "play": 33,
    "play B": 3177252,
    "ref BS": 28,
    "ref absent": 1360,
    "ref arena": 2213,
    "ref board": 5217,
    "ref external": 2567,
    "rows": 11385,
    "scanner": 25,
    "scanner B": 12018,
    "snakes/heads": 5909,
    "snakes/heads B": 7940618,
    "snakes/tails": 4976,
    "snakes/tails B": 6213906,
    "social": 157,
    "social B": 34572360,
    "ua Chrome": 6087,
    "ua Firefox": 545,
    "ua Safari": 293,
    "ua Slack": 1,
    "ua bot": 74,
    "ua other": 4385,
    "unknown": 243,
    "unknown B": 20300350
  },
  "2026-12-11": {
    "200": 6623,
    "206": 115,
    "304": 2330,
    "400": 9,
    "404": 823,
    "GET": 10053,
    "HEAD": 152,
    "None": 315,
    "POST": 9,
    "assets": 2,
    "assets B": 1179,
    "broadcast": 1,
    "broadcast B": 870,
    "events": 75,
    "events B": 8161559,
    "favicon.ico": 24,
    "favicon.ico B": 690264,
    "no bytes": 423,
    "other method": 1,
    "play": 106,
    "play B": 35800335,
    "ref BS": 28,
    "ref absent": 1888,
    "ref arena": 1410,
    "ref board": 5471,
    "ref external": 1418,
    "rows": 10215,
    "scanner": 15,
    "scanner B": 9028,
    "snakes/heads": 5335,
    "snakes/heads B": 6247228,
    "snakes/tails": 4197,
    "snakes/tails B": 4855260,
    "social": 170,
    "social B": 34788118,
    "ua Chrome": 5497,
    "ua Discord": 1,
    "ua Firefox": 436,
    "ua Safari": 116,
    "ua bot": 75,
    "ua other": 4090,
    "unknown": 290,
    "unknown B": 15844267
  },
  "2026-12-12": {
    "200": 9545,
    "206": 110,
    "304": 1659,
    "400": 61,
    "401": 2,
    "404": 3192,
    "405": 1,
    "?": 29,
    "CONNECT": 1,
    "GET": 14906,
    "HEAD": 117,
    "None": 514,
    "OPTIONS": 6,
    "POST": 20,
    "PROPFIND": 1,
    "events": 15,
    "events B": 1932487,
    "favicon.ico": 31,
    "favicon.ico B": 823104,
    "no bytes": 642,
    "other method": 4,
    "partners": 1,
    "partners B": 21848,
    "play": 39,
    "play B": 8166509,
    "ref BS": 5,
    "ref absent": 4441,
    "ref arena": 1199,
    "ref board": 4897,
    "ref external": 4542,
    "rows": 15084,
    "scanner": 305,
    "scanner B": 87989,
    "snakes/heads": 7546,
    "snakes/heads B": 9226483,
    "snakes/tails": 6391,
    "snakes/tails B": 6927311,
    "social": 109,
    "social B": 25935259,
    "ua Chrome": 7330,
    "ua Firefox": 401,
    "ua Safari": 132,
    "ua bot": 100,
    "ua other": 7121,
    "unknown": 647,
    "unknown B": 17671429
  },
  "all": {
    "200": 61804,
    "206": 1188,
    "304": 14070,
    "400": 173,
    "401": 2,
    "404": 5845,
    "405": 3,
    "502": 2,
    "?": 58,
    "CONNECT": 3,
    "GET": 83742,
    "HEAD": 1359,
    "None": 2193,
    "OPTIONS": 17,
    "POST": 85,
    "PROPFIND": 1,
    "assets": 4,
    "assets B": 2376,
    "broadcast": 1,
    "broadcast B": 870,
    "emails": 2,
    "emails B": 249286,
    "events": 132,
    "events B": 14055405,
    "favicon.ico": 179,
    "favicon.ico B": 4837834,
    "no bytes": 3322,
    "other method": 15,
    "partners": 1,
    "partners B": 21848,
    "play": 244,
    "play B": 76443768,
    "public": 2,
    "public B": 1197,
    "ref BS": 104,
    "ref absent": 13707,
    "ref arena": 13598,
    "ref board": 31827,
    "ref external": 26044,
    "rows": 85280,
    "scanner": 833,
    "scanner B": 291120,
    "snakes/heads": 44622,
    "snakes/heads B": 59524295,
    "snakes/tails": 36206,
    "snakes/tails B": 43978361,
    "social": 849,
    "social B": 188330211,
    "ua Chrome": 48834,
    "ua Discord": 2,
    "ua Edge": 1,
    "ua Firefox": 2638,
    "ua Safari": 1465,
    "ua Slack": 3,
    "ua bot": 753,
    "ua other": 31584,
    "unknown": 2205,
    "unknown B": 99265026
  }
}
```

### exporter

```json
{
  "2026-12-06": {
    "engine set": 84,
    "errors": 43,
    "games": 207,
    "gif": 43,
    "other": 6,
    "p50": 6.177,
    "p95": 21.043,
    "p99": 30.666,
    "peak": 2,
    "ref absent": 43,
    "rows": 429,
    "timings": 168,
    "ua Chrome": 1,
    "ua bot": 42,
    "whole": 212
  },
  "2026-12-07": {
    "?engine_url": 5,
    "engine set": 3206,
    "errors": 738,
    "games": 5739,
    "gif": 738,
    "other": 1135,
    "p50": 6.867,
    "p95": 24.111,
    "p99": 34.807,
    "peak": 4,
    "ref absent": 738,
    "rows": 12928,
    "timings": 5162,
    "ua Chrome": 23,
    "ua bot": 715,
    "whole": 5893
  },
  "2026-12-08": {
    "?engine_url": 1,
    "engine set": 3565,
    "errors": 20,
    "games": 4181,
    "gif": 20,
    "other": 171,
    "p50": 7.877,
    "p95": 24.99,
    "p99": 35.03,
    "peak": 2,
    "ref BS": 3,
    "ref absent": 15,
    "ref external": 2,
    "rows": 8641,
    "timings": 4216,
    "ua Chrome": 16,
    "ua Safari": 3,
    "ua other": 1,
    "whole": 4234
  },
  "2026-12-09": {
    "?engine_url": 2,
    "engine set": 3197,
    "errors": 24,
    "games": 3974,
    "gif": 24,
    "other": 143,
    "p50": 7.325,
    "p95": 22.011,
    "p99": 30.627,
    "peak": 2,
    "ref BS": 1,
    "ref absent": 22,
    "ref external": 1,
    "rows": 8138,
    "timings": 3973,
    "ua Chrome": 22,
    "ua Firefox": 1,
    "ua bot": 1,
    "whole": 3998
  },
  "2026-12-10": {
    "?engine_url": 1,
    "engine set": 2423,
    "errors": 16,
    "games": 4807,
    "gif": 16,
    "other": 448,
    "p50": 5.228,
    "p95": 19.805,
    "p99": 27.199,
    "peak": 2,
    "ref absent": 16,
    "rows": 10068,
    "timings": 4793,
    "ua Chrome": 15,
    "ua Firefox": 1,
    "whole": 4811
  },
  "2026-12-11": {
    "engine set": 3609,
    "errors": 26,
    "games": 5405,
    "gif": 26,
    "other": 1360,
    "p50": 6.234,
    "p95": 22.231,
    "p99": 31.341,
    "peak": 2,
    "ref absent": 25,
    "ref external": 1,
    "rows": 12226,
    "timings": 5407,
    "ua Chrome": 4,
    "ua other": 22,
    "whole": 5433
  },
  "2026-12-12": {
    "?engine_url": 11,
    "engine set": 3856,
    "errors": 95,
    "games": 4872,
    "gif": 95,
    "other": 5216,
    "p50": 7.626,
    "p95": 23.492,
    "p99": 33.982,
    "peak": 2,
    "ref BS": 26,
    "ref absent": 69,
    "rows": 15028,
    "timings": 4811,
    "ua Chrome": 17,
    "ua bot": 49,
    "ua other": 29,
    "whole": 4906
  },
  "all": {
    "?engine_url": 20,
    "engine set": 19940,
    "errors": 962,
    "games": 28983,
    "gif": 962,
    "other": 8479,
    "p50": 6.776,
    "p95": 22.689,
    "p99": 32.455,
    "ref BS": 30,
    "ref absent": 928,
    "ref external": 4,
    "rows": 67458,
    "timings": 28530,
    "ua Chrome": 98,
    "ua Firefox": 2,
    "ua Safari": 3,
    "ua bot": 807,
    "ua other": 52,
    "whole": 29487
  }
}
```

The two Replit SVGs retain upstream CRLF. Use `git -c core.whitespace=cr-at-eol diff --cached --check` to distinguish them from trailing spaces.

## Catalog union

Arena base 11233a1b415e356013a0cb50c62cf3649a903ffb. The default check selected server/src/customizations/catalog_art. Before the move it selected server/tests/fixtures/design_kit/catalog. Override with --catalog DIR. Only direct SVG filenames count, independent of catalog.rs image_override aliases. The listing sizes and advertised MD5s were checked against captured bytes. Of 193 bucket and 198 vendor files (109 heads and 89 tails), 184 are identical, nine bucket-only, fourteen vendor-only. No shared file differs.

| File | Bucket bytes / SHA256 | Vendor bytes / SHA256 | Comparison |
|---|---|---|---|
| heads/all-seeing.svg | 3263 ab6b3c3663bb49943565e9fea7e152a7285fc82fc12706a88825cac56060549c | 3263 ab6b3c3663bb49943565e9fea7e152a7285fc82fc12706a88825cac56060549c | identical |
| heads/alligator.svg | 748 edf95f835b766059e9a3b6869a5ab83667b9b0ae5250a6765c059835af39729d | 748 edf95f835b766059e9a3b6869a5ab83667b9b0ae5250a6765c059835af39729d | identical |
| heads/antelope.svg | 1931 ef599a836c75144c6f78f7a663a7141299d407a0d16c1a2251a3cbea168f2990 | 1931 ef599a836c75144c6f78f7a663a7141299d407a0d16c1a2251a3cbea168f2990 | identical |
| heads/baseball.svg | 1903 1c5b2129f86a1445707262fd7690a6ecc5cf738398e43ddf84497d1e9dcc1298 | 1903 1c5b2129f86a1445707262fd7690a6ecc5cf738398e43ddf84497d1e9dcc1298 | identical |
| heads/beach-puffin-special.svg | 1723 c4aaf2ac06c2cbd06530f9f9b8efae120bdf445716634c623331fabbc4490c82 | 1723 c4aaf2ac06c2cbd06530f9f9b8efae120bdf445716634c623331fabbc4490c82 | identical |
| heads/beach-puffin.svg | 1633 46e6e7b51e947822875bb701c88c779da4cda017bf6e95391fbe636ca25615bf | 1633 46e6e7b51e947822875bb701c88c779da4cda017bf6e95391fbe636ca25615bf | identical |
| heads/bee.svg | 904 54a39b021e2f7ecc8e97bf2e131502ce535b8a07c6d20f4f3cd46970e0b7f255 | 904 54a39b021e2f7ecc8e97bf2e131502ce535b8a07c6d20f4f3cd46970e0b7f255 | identical |
| heads/beluga.svg | 174 7e3fca5cdf16e845b76bcab9f35ac57e7633ff632bd6ee576fca558b5c674358 | 174 7e3fca5cdf16e845b76bcab9f35ac57e7633ff632bd6ee576fca558b5c674358 | identical |
| heads/bendr.svg | 523 f39940e6cd9527cc19cec6d76114042b5ae4619a86e0c0366569cdfe3d757aa4 | 523 f39940e6cd9527cc19cec6d76114042b5ae4619a86e0c0366569cdfe3d757aa4 | identical |
| heads/bird.svg | 671 fd60a79fb843d7b8191e919103075fd3644a54239d1b79a621e7dc38ad8c0dcf | 671 fd60a79fb843d7b8191e919103075fd3644a54239d1b79a621e7dc38ad8c0dcf | identical |
| heads/bonhomme.svg | 1671 5c347031dfe1fef968787f7a0b4cacc1f69d3eccd409c59adf9ebe1a9d601860 | 1671 5c347031dfe1fef968787f7a0b4cacc1f69d3eccd409c59adf9ebe1a9d601860 | identical |
| heads/bull.svg | 875 8ffff40351a5e9bdd8d47ebb91c7b3df9b6f1add653f9135a7d233177007de61 | 875 8ffff40351a5e9bdd8d47ebb91c7b3df9b6f1add653f9135a7d233177007de61 | identical |
| heads/caffeine.svg | 1020 fa426cdb7f816ceec539589939dd4faebd305bd55743ab03ab43418efcf83abe | 1020 fa426cdb7f816ceec539589939dd4faebd305bd55743ab03ab43418efcf83abe | identical |
| heads/cat.svg | 1278 8d57a698353783201b3722ee0487bede96e0dbd32b7e020bb02f1b0ced5a5cc7 | 1278 8d57a698353783201b3722ee0487bede96e0dbd32b7e020bb02f1b0ced5a5cc7 | identical |
| heads/chef.svg | 1809 bee4a42f1b2076615be6bb7a70fe6221b43884ed3fe61853839362daa692e763 | 1809 bee4a42f1b2076615be6bb7a70fe6221b43884ed3fe61853839362daa692e763 | identical |
| heads/chicken.svg | 1650 1a3174b07dfdd449388bc4eec3a0360b83872c381a00263f43fa0043e7a172dc | 1650 1a3174b07dfdd449388bc4eec3a0360b83872c381a00263f43fa0043e7a172dc | identical |
| heads/chomp.svg | 315 a86a4ddc27f37471057e05735bb708a52fcba0b75167b096bc8dbc07fbbbf01d | 315 a86a4ddc27f37471057e05735bb708a52fcba0b75167b096bc8dbc07fbbbf01d | identical |
| heads/clean-sweep.svg | — | 315 a86a4ddc27f37471057e05735bb708a52fcba0b75167b096bc8dbc07fbbbf01d | vendor-only |
| heads/comet.svg | 501 a2b1158d7906eac8a4ae8c56835030eee580b15b6879ddeee9b77959f73d4693 | 501 a2b1158d7906eac8a4ae8c56835030eee580b15b6879ddeee9b77959f73d4693 | identical |
| heads/cosmic-horror-special.svg | 2479 5390a0ff34265fca1a575dd2ed0b2fbcc8de1699641a3608962ee3a944b07171 | 2479 5390a0ff34265fca1a575dd2ed0b2fbcc8de1699641a3608962ee3a944b07171 | identical |
| heads/cosmic-horror.svg | 2034 1910cf917789bc13468f703a8033458382cc666b0efefda597c18c8759db0acf | 2034 1910cf917789bc13468f703a8033458382cc666b0efefda597c18c8759db0acf | identical |
| heads/crystal-power.svg | 3856 239868fed359c55e8fcc7bad18cc2eab221d4cbdf4dac27bb47e247894e66b55 | 3856 239868fed359c55e8fcc7bad18cc2eab221d4cbdf4dac27bb47e247894e66b55 | identical |
| heads/cute-dragon.svg | 2455 3707db341f46ef5cedf5d8c421252dee511be0ce577d23644d6028245b15a179 | 2455 3707db341f46ef5cedf5d8c421252dee511be0ce577d23644d6028245b15a179 | identical |
| heads/dead.svg | 416 c40b4eb240df92344220d924a97a7ac926d4b196deb211f5f3a4863c02a5c727 | 416 c40b4eb240df92344220d924a97a7ac926d4b196deb211f5f3a4863c02a5c727 | identical |
| heads/default.svg | 256 536777c4e60567c667f9cb4510ee4535c9e987419eeb7a050e7cc828e68a01b4 | 256 536777c4e60567c667f9cb4510ee4535c9e987419eeb7a050e7cc828e68a01b4 | identical |
| heads/do-sammy.svg | 610 04be70ed1e9fefc0cd42ea9310110d56b2a8c341ec9893ef8574dfb9109d099d | 610 04be70ed1e9fefc0cd42ea9310110d56b2a8c341ec9893ef8574dfb9109d099d | identical |
| heads/double-kill.svg | — | 1088 7ffd5f4c38172cae4978df59efe9008e7d27dda0e9aff9b4038657a4d000eb09 | vendor-only |
| heads/dragon.svg | 1778 ba90ac7f7f2bc9026730e0ace1e34b4ee5ebc0a7fd2157334050cc62ff796ec5 | 1778 ba90ac7f7f2bc9026730e0ace1e34b4ee5ebc0a7fd2157334050cc62ff796ec5 | identical |
| heads/drill.svg | 1088 7ffd5f4c38172cae4978df59efe9008e7d27dda0e9aff9b4038657a4d000eb09 | 1088 7ffd5f4c38172cae4978df59efe9008e7d27dda0e9aff9b4038657a4d000eb09 | identical |
| heads/duck.svg | 1228 2811c9ec3ccd5148461fbe8d8f78fabe40249e1f35d857116e38fcf23e6a75a7 | 1228 2811c9ec3ccd5148461fbe8d8f78fabe40249e1f35d857116e38fcf23e6a75a7 | identical |
| heads/earmuffs.svg | 682 eb72dac0e99f40695750a849385aee1b26bfdcd515baed58aa3bd37ca9e8e4a0 | 682 eb72dac0e99f40695750a849385aee1b26bfdcd515baed58aa3bd37ca9e8e4a0 | identical |
| heads/eel.svg | 504 8d7b600694332af5cbe81d3f973d169f428473b6dca7456b169baca7a73d5c45 | 504 8d7b600694332af5cbe81d3f973d169f428473b6dca7456b169baca7a73d5c45 | identical |
| heads/egg.svg | 637 6a9b54807e1eb5ded5b2cf68b18a8c3d8106a245f27fe54616447ceda6189014 | 637 6a9b54807e1eb5ded5b2cf68b18a8c3d8106a245f27fe54616447ceda6189014 | identical |
| heads/empty.svg | 80 93f18d455a6ec259982d66da45350f349baf22afbe84341fa655ddee50bad4db | — | bucket-only |
| heads/evil.svg | 224 0b81f6b49b958757aede87eae1d5bfd195bed52eb291ad861404a22edf35afeb | 224 0b81f6b49b958757aede87eae1d5bfd195bed52eb291ad861404a22edf35afeb | identical |
| heads/fang.svg | 313 58088dba9f664194db00a52d115019720f7df122f110ae23aa913e9b5ceb2930 | 313 58088dba9f664194db00a52d115019720f7df122f110ae23aa913e9b5ceb2930 | identical |
| heads/ferret.svg | 1502 c9c509516e3582ee47c8c9906e8900c70737b925d03fa0e96b2503309690c750 | 1502 c9c509516e3582ee47c8c9906e8900c70737b925d03fa0e96b2503309690c750 | identical |
| heads/fish.svg | 1454 f6c1089cdfdb5dcbca0326e8b07af8128879801eeabd2af640ad61aa167cdcde | 1454 f6c1089cdfdb5dcbca0326e8b07af8128879801eeabd2af640ad61aa167cdcde | identical |
| heads/flytrap.svg | 3917 27d9bf66fca11703bdffcfeeb819a0d97d5d31c28880b2edd30945b7b0dc9cb1 | 3917 27d9bf66fca11703bdffcfeeb819a0d97d5d31c28880b2edd30945b7b0dc9cb1 | identical |
| heads/football.svg | 1262 0602bf9781e8cb78521cad7dc0f99066cd6d0d771af74e4d3c4b35b13e518d71 | 1262 0602bf9781e8cb78521cad7dc0f99066cd6d0d771af74e4d3c4b35b13e518d71 | identical |
| heads/frog.svg | 797 c3af12960c90d1d07c8e2ec99308f61cb9a4a2130cf1bcc6359e3cee35f2fdcf | 797 c3af12960c90d1d07c8e2ec99308f61cb9a4a2130cf1bcc6359e3cee35f2fdcf | identical |
| heads/gamer.svg | 1317 dc438a3304b8aefd4147e0aaf9917f7932af35acf39b9ee70b901a02d639a259 | 1317 dc438a3304b8aefd4147e0aaf9917f7932af35acf39b9ee70b901a02d639a259 | identical |
| heads/ghost.svg | 2017 65284958a5123558dd45ffeec2e6e795dcc8802751778549c0b524f03727972b | 2017 65284958a5123558dd45ffeec2e6e795dcc8802751778549c0b524f03727972b | identical |
| heads/giant-slayer.svg | — | 884 acaf510ac9a4cbd8363a587893013b6ad8e34f5bd9492bcd681f6d7b2e79cbfb | vendor-only |
| heads/glasses.svg | 1371 98999981fb5a3dba24f408b5ce326cf79a1eeda466ddab9ecc565b5c18744ce7 | 1371 98999981fb5a3dba24f408b5ce326cf79a1eeda466ddab9ecc565b5c18744ce7 | identical |
| heads/guitar.svg | 2047 a3a52ecc0aad9718ba714ede23f0e89188added2538ee6cd671d41a571666973 | 2047 a3a52ecc0aad9718ba714ede23f0e89188added2538ee6cd671d41a571666973 | identical |
| heads/happy.svg | 494 c6d9074e6a336860742985fd8401c8e85d659cd9c74f90906c7b7bbdf9178970 | 494 c6d9074e6a336860742985fd8401c8e85d659cd9c74f90906c7b7bbdf9178970 | identical |
| heads/horse.svg | 955 0ac2e27c9a83c721739c04976b23fa36d535f63638d61797d8fbc1daad6544fa | 955 0ac2e27c9a83c721739c04976b23fa36d535f63638d61797d8fbc1daad6544fa | identical |
| heads/hydra.svg | 2377 8c67589269e0662edc8e654e037abc8734b3c7702b83930b98752bae07961f8e | 2377 8c67589269e0662edc8e654e037abc8734b3c7702b83930b98752bae07961f8e | identical |
| heads/iguana.svg | 434 1665b2f2975103da2f61c71c3bb081314c9e08ffcc8444bd64deee02a45256ab | 434 1665b2f2975103da2f61c71c3bb081314c9e08ffcc8444bd64deee02a45256ab | identical |
| heads/jackolantern.svg | 6681 d9848c7d42c014d07ea902d61570b9026c68ec4b439de3460337eaa9ea25d076 | 6681 d9848c7d42c014d07ea902d61570b9026c68ec4b439de3460337eaa9ea25d076 | identical |
| heads/judge.svg | 2312 96792e529c4d1f209b11f27b29ac121b98b00da92cb6ef372127d0c345d3bf6e | 2312 96792e529c4d1f209b11f27b29ac121b98b00da92cb6ef372127d0c345d3bf6e | identical |
| heads/knight.svg | 1245 928df31104f4365b82ca0bbad028424c98d59107e1b1771063d7e522348c14b5 | 1245 928df31104f4365b82ca0bbad028424c98d59107e1b1771063d7e522348c14b5 | identical |
| heads/ladybug.svg | 1371 11f199e4b2c4b8f4fd37081d3a5f7263dcbb1d8957eeeb717877929900c81db3 | 1371 11f199e4b2c4b8f4fd37081d3a5f7263dcbb1d8957eeeb717877929900c81db3 | identical |
| heads/lantern-fish.svg | 865 0a45f60fc1bf800a3e3617d601329f9cbde7cb1d272a016f869607501ab7c598 | 865 0a45f60fc1bf800a3e3617d601329f9cbde7cb1d272a016f869607501ab7c598 | identical |
| heads/mask.svg | 1005 e5a26e23c02aebb177f14d97ae736c5fc2c8ecaa617d602174dc3e9dc373d63f | 1005 e5a26e23c02aebb177f14d97ae736c5fc2c8ecaa617d602174dc3e9dc373d63f | identical |
| heads/max-snake.svg | — | 748 edf95f835b766059e9a3b6869a5ab83667b9b0ae5250a6765c059835af39729d | vendor-only |
| heads/missile.svg | 894 402ca921a3b848ab46de6d8885d31e25197a91cc4fb74a60159c7b64a8ec7d14 | 894 402ca921a3b848ab46de6d8885d31e25197a91cc4fb74a60159c7b64a8ec7d14 | identical |
| heads/mlh-gene.svg | 4661 6e858a5c2291ada1814d3579643b926bd98ea2741d8cc0a467bc6a4a1a9a6940 | 4661 6e858a5c2291ada1814d3579643b926bd98ea2741d8cc0a467bc6a4a1a9a6940 | identical |
| heads/monkey.svg | 1682 42ea73daf559f86d19e90aa75cddff269725336f4c59a66acfe3f904426563d7 | 1682 42ea73daf559f86d19e90aa75cddff269725336f4c59a66acfe3f904426563d7 | identical |
| heads/moto-helmet.svg | 594 960882ed362e525dfdd159719ec90635a0d3b6fd9818da7b7b436773aa4c1f28 | 594 960882ed362e525dfdd159719ec90635a0d3b6fd9818da7b7b436773aa4c1f28 | identical |
| heads/moustache.svg | 656 d0278600d838ac3a34ba569fed049cded71f3883ce11fbd56954679c34a56188 | 656 d0278600d838ac3a34ba569fed049cded71f3883ce11fbd56954679c34a56188 | identical |
| heads/nr-rocket.svg | 2470 56106a18a373418cb752476e7354d02fcc97d04e8bdbe9f4266de1d5d5e809ac | 2470 56106a18a373418cb752476e7354d02fcc97d04e8bdbe9f4266de1d5d5e809ac | identical |
| heads/occupy-corners.svg | — | 469 1383bd23623a21c64fd6c392c2c4b9ccba6ea4493a85beb188ef7c027c235c12 | vendor-only |
| heads/orca.svg | 1670 0906b00e60ec56a6eb2c5015cca3993f1815eec2b299625a0a4cbf2d936241aa | 1670 0906b00e60ec56a6eb2c5015cca3993f1815eec2b299625a0a4cbf2d936241aa | identical |
| heads/pig.svg | 1166 b7b56c452840b17508acd28fa6330a5f62359d21232de6088fd4b81b5a832711 | 1166 b7b56c452840b17508acd28fa6330a5f62359d21232de6088fd4b81b5a832711 | identical |
| heads/pirate-special.svg | 5833 18b9538f76b5989f8000dc10741991f48a173e94bc45256db4b7bc07fbab79ce | 5833 18b9538f76b5989f8000dc10741991f48a173e94bc45256db4b7bc07fbab79ce | identical |
| heads/pirate.svg | 6842 d071db785a4268d988f846026e9e3e8da6d1dc475029425b7089134c88f61749 | 6842 d071db785a4268d988f846026e9e3e8da6d1dc475029425b7089134c88f61749 | identical |
| heads/pixel-round.svg | 292 490e7c21cd31036af7f512e98d69230112c8224163ae49df305b9c350194d529 | 292 490e7c21cd31036af7f512e98d69230112c8224163ae49df305b9c350194d529 | identical |
| heads/pixel.svg | 371 138dcb292c18457b589e711ac8a368918ea12ff7fdc8ebc7ef85e60679caca62 | 371 138dcb292c18457b589e711ac8a368918ea12ff7fdc8ebc7ef85e60679caca62 | identical |
| heads/pop-star.svg | 801 547c506d664562ad3c1272b24c0067fb45a8ea0231161e1491dfc06b2f787f7c | 801 547c506d664562ad3c1272b24c0067fb45a8ea0231161e1491dfc06b2f787f7c | identical |
| heads/pruzze-special.svg | 5958 ed7b72a26fb369afda4aa3378ea50797c03026ed4104cb69b09be1b03034ed39 | — | bucket-only |
| heads/pumpkin.svg | 4286 2b6aeda5e2d44c7186a05d18d2a41ecdc4299e7c129df7241e55bb3512e348b0 | 4286 2b6aeda5e2d44c7186a05d18d2a41ecdc4299e7c129df7241e55bb3512e348b0 | identical |
| heads/queen.svg | 1122 160afea748173ed244ae3e447fc78d802e2cfe8452169f6f910e15fd070cb78f | 1122 160afea748173ed244ae3e447fc78d802e2cfe8452169f6f910e15fd070cb78f | identical |
| heads/rattler.svg | 545 e3d552dabeb7973d11bc38e0d28d54b4c4268d1ce7bd594069fcc86984eab231 | 545 e3d552dabeb7973d11bc38e0d28d54b4c4268d1ce7bd594069fcc86984eab231 | identical |
| heads/rbc-bowler.svg | 1590 c316906b7156d9d1638218df55889dd13206f8def7dca0fa2257b205ae6fb54e | 1590 c316906b7156d9d1638218df55889dd13206f8def7dca0fa2257b205ae6fb54e | identical |
| heads/replit-mark.svg | 1550 bed1b2d8e15f6660744d907cd81f817dbfe14a510afb72f77f59321dde7ebdc1 | 1550 bed1b2d8e15f6660744d907cd81f817dbfe14a510afb72f77f59321dde7ebdc1 | identical |
| heads/rocket-helmet.svg | 954 1f0ee7cc814626b278405239d791b32d1f1fef1c37e3bfd08baf15ba998fee39 | 954 1f0ee7cc814626b278405239d791b32d1f1fef1c37e3bfd08baf15ba998fee39 | identical |
| heads/rose.svg | 3028 3a662cde2a0fbf18314df86cf6823272ade7260a837439b61653aa89c70ed73d | 3028 3a662cde2a0fbf18314df86cf6823272ade7260a837439b61653aa89c70ed73d | identical |
| heads/rudolph.svg | 587 b38e71a9992ccbabb67e5a5803f02d0b204123d35f3c8508d1f20598c41d3d92 | 587 b38e71a9992ccbabb67e5a5803f02d0b204123d35f3c8508d1f20598c41d3d92 | identical |
| heads/safe.svg | 295 997bbc275964b213eca0aae504046cd94b13ddee060793a1fefb6616e85a10d5 | 295 997bbc275964b213eca0aae504046cd94b13ddee060793a1fefb6616e85a10d5 | identical |
| heads/sand-worm.svg | 318 7f864d80f5e9cea655f3aaa37a62a6e74a240367ec30db96c934a4c52415bcf4 | 318 7f864d80f5e9cea655f3aaa37a62a6e74a240367ec30db96c934a4c52415bcf4 | identical |
| heads/scarf.svg | 4091 f4076749733c04254726b67fd57ac30e0ec4c6f4ebc07763201c1dd8c33430c0 | 4091 f4076749733c04254726b67fd57ac30e0ec4c6f4ebc07763201c1dd8c33430c0 | identical |
| heads/season-one.svg | — | 494 c6d9074e6a336860742985fd8401c8e85d659cd9c74f90906c7b7bbdf9178970 | vendor-only |
| heads/shades.svg | 225 c1d7a38caeeb61cddf9c05857eded0b8d4868789ab345408d09245276bb62d56 | 225 c1d7a38caeeb61cddf9c05857eded0b8d4868789ab345408d09245276bb62d56 | identical |
| heads/shark.svg | 884 acaf510ac9a4cbd8363a587893013b6ad8e34f5bd9492bcd681f6d7b2e79cbfb | 884 acaf510ac9a4cbd8363a587893013b6ad8e34f5bd9492bcd681f6d7b2e79cbfb | identical |
| heads/silly.svg | 326 197ff5b1d31df14542524b500ffbdf1f04116acc0fbf88f318afe04812c824d5 | 326 197ff5b1d31df14542524b500ffbdf1f04116acc0fbf88f318afe04812c824d5 | identical |
| heads/singer.svg | 785 1eeedaf6052046e15a752199143e216c0f2afc22b894d21f3e5e76c15d2289a3 | 785 1eeedaf6052046e15a752199143e216c0f2afc22b894d21f3e5e76c15d2289a3 | identical |
| heads/ski.svg | 577 5f9e80a7115091c714ea1c6e3474b3d4f9429411001968fd204d4aea2dcd2fc4 | 577 5f9e80a7115091c714ea1c6e3474b3d4f9429411001968fd204d4aea2dcd2fc4 | identical |
| heads/sleepy.svg | 515 4b56654e66c461c3083e9be50a01a799ab15636b339eed1510cd1c58f03404c7 | 515 4b56654e66c461c3083e9be50a01a799ab15636b339eed1510cd1c58f03404c7 | identical |
| heads/smart-caterpillar.svg | 2541 19b112762acf5b3b6a0dbb6c9fb49a542d829167e0e6881245e56965c03b1754 | 2541 19b112762acf5b3b6a0dbb6c9fb49a542d829167e0e6881245e56965c03b1754 | identical |
| heads/smile.svg | 267 f1bdb95cfe41f1b5c67375b1a1208dccb14e3d06cf006bebd2d9576514f44d83 | 267 f1bdb95cfe41f1b5c67375b1a1208dccb14e3d06cf006bebd2d9576514f44d83 | identical |
| heads/snail.svg | 906 6a04eba77ecd1f7b218feb544a148a5ec218aa71c39570a1bf1947e442c6ee51 | 906 6a04eba77ecd1f7b218feb544a148a5ec218aa71c39570a1bf1947e442c6ee51 | identical |
| heads/sneaky.svg | 469 1383bd23623a21c64fd6c392c2c4b9ccba6ea4493a85beb188ef7c027c235c12 | 469 1383bd23623a21c64fd6c392c2c4b9ccba6ea4493a85beb188ef7c027c235c12 | identical |
| heads/snow-worm.svg | 6020 e55dbc1711b5a1cb35703de28f1f4ac8c24d173911c56b91b573e4f2df4329ec | 6020 e55dbc1711b5a1cb35703de28f1f4ac8c24d173911c56b91b573e4f2df4329ec | identical |
| heads/snowman.svg | 2017 5d1ed6a5275aae67f4fde5fdfa70867774256f2e3d6fe4068b78393a3c7dc34a | 2017 5d1ed6a5275aae67f4fde5fdfa70867774256f2e3d6fe4068b78393a3c7dc34a | identical |
| heads/space-helmet.svg | 1802 125b0a8be29bd68b4114325f733c6610a80ac76d41db9ecf1a607b688a99de52 | 1802 125b0a8be29bd68b4114325f733c6610a80ac76d41db9ecf1a607b688a99de52 | identical |
| heads/starter-ladder.svg | — | 16955 8863dcfd540e92a03ba17a1f4c55e188a758383216060f6fa8ad181538622c2c | vendor-only |
| heads/submarine.svg | 1248 fc6c27bcb6028182f96c92a63960d8473558d8220aa562e47c230fe60e1ab2b4 | 1248 fc6c27bcb6028182f96c92a63960d8473558d8220aa562e47c230fe60e1ab2b4 | identical |
| heads/subway.svg | 1666 5202817ce842741e6e04b6280d454270ea70ff5fc64b0c38240e701a557373b3 | 1666 5202817ce842741e6e04b6280d454270ea70ff5fc64b0c38240e701a557373b3 | identical |
| heads/superhero.svg | 539 e93ce6c5c1cfbc2c94e4e94c9017c480e38e25b9f8b66c196348a4a910ca8ea3 | 539 e93ce6c5c1cfbc2c94e4e94c9017c480e38e25b9f8b66c196348a4a910ca8ea3 | identical |
| heads/survive-box.svg | — | 1368 98c790d2f7ca5f77700b118c201f512fc487c1d2a5928429e5464e284f150215 | vendor-only |
| heads/test-mlh-giraffe-head.svg | 2823 1e3a52a24b8a955c1bd13f0f3b9aa36169aa977d7e4b2597125d3e2867b82dc7 | — | bucket-only |
| heads/test-mlh-giraffe.svg | 2966 3f9fa2e755065b31812b439d18caa625ff4ddb0d6d2872fab8ab506fab2bfd0e | — | bucket-only |
| heads/tiger-king.svg | 4522 c68bc0add5b9eb0cceedbc6e6b1f835fb03fb046ac625181942e3025dac9e03a | 4522 c68bc0add5b9eb0cceedbc6e6b1f835fb03fb046ac625181942e3025dac9e03a | identical |
| heads/tongue.svg | 260 aa6dd66c96e146de3222e902fc0f57e51c094098f685edd3c14648fc8b48589f | 260 aa6dd66c96e146de3222e902fc0f57e51c094098f685edd3c14648fc8b48589f | identical |
| heads/top-hat.svg | 2380 21f4418c980c0ba490aad7d03795680ce4d26b72204e956135abfa2203f9cffe | 2380 21f4418c980c0ba490aad7d03795680ce4d26b72204e956135abfa2203f9cffe | identical |
| heads/train.svg | 1776 abc3daaf8afa11a4fa879a33e3fa92b436c542b1b3b3a1a44426ea86cd645340 | 1776 abc3daaf8afa11a4fa879a33e3fa92b436c542b1b3b3a1a44426ea86cd645340 | identical |
| heads/trans-rights-scarf.svg | 935 6eff7844480ee78b6d39965b2d4f4e558a64ec28526975cc9ee82f33ad6870b8 | 935 6eff7844480ee78b6d39965b2d4f4e558a64ec28526975cc9ee82f33ad6870b8 | identical |
| heads/turtle.svg | 3174 28c56d18c0536589c49ac81dd56a0f807a62d0c63cc4a0751e86bf4520f9e610 | 3174 28c56d18c0536589c49ac81dd56a0f807a62d0c63cc4a0751e86bf4520f9e610 | identical |
| heads/villain.svg | 684 741dd19e45f792bd80ae6ba858824ac1db871382f0550afaef347c10db266f1a | 684 741dd19e45f792bd80ae6ba858824ac1db871382f0550afaef347c10db266f1a | identical |
| heads/viper.svg | 545 e3d552dabeb7973d11bc38e0d28d54b4c4268d1ce7bd594069fcc86984eab231 | — | bucket-only |
| heads/whale.svg | 1436 76ca86ffdbd90eb2f9c5456e310489a6a22998421c3c599e961c1ef6b8101be0 | 1436 76ca86ffdbd90eb2f9c5456e310489a6a22998421c3c599e961c1ef6b8101be0 | identical |
| heads/workout.svg | 576 0e0c9455f835414819d0ff7934f19de43f03a80a51a2f5ec249304fb5017a209 | 576 0e0c9455f835414819d0ff7934f19de43f03a80a51a2f5ec249304fb5017a209 | identical |
| tails/alligator.svg | 248 31fd7c343a7b9d498c4bbe7a6ec575a35dd61365fe91cbb1f8d9aff150f876fc | 248 31fd7c343a7b9d498c4bbe7a6ec575a35dd61365fe91cbb1f8d9aff150f876fc | identical |
| tails/antelope.svg | 369 afdb3aca40bab6acaf55fcacf56190dc2a81e6f6190b30349e8f4756079136a4 | 369 afdb3aca40bab6acaf55fcacf56190dc2a81e6f6190b30349e8f4756079136a4 | identical |
| tails/beach-puffin-special.svg | 4617 f21e2f8f514708afc1647956e6abadce7dcfec6e5d4617d4eedd2e70b056f08f | 4617 f21e2f8f514708afc1647956e6abadce7dcfec6e5d4617d4eedd2e70b056f08f | identical |
| tails/beach-puffin.svg | 2907 c60f0af5b0a5209f5f4e9c62a0d779bf19078a55cd1d7f0cd91ae057e2606ddf | 2907 c60f0af5b0a5209f5f4e9c62a0d779bf19078a55cd1d7f0cd91ae057e2606ddf | identical |
| tails/bee.svg | 384 f553bb75d2c49c50cf2a74f8bd0701f8c71661bf88edf05aca3c230006973579 | 384 f553bb75d2c49c50cf2a74f8bd0701f8c71661bf88edf05aca3c230006973579 | identical |
| tails/block-bum.svg | 112 078ebafd60c1a498298c94dc3710b28c69a21ce31f6f29f8a28063fa9b606c44 | 112 078ebafd60c1a498298c94dc3710b28c69a21ce31f6f29f8a28063fa9b606c44 | identical |
| tails/bolt.svg | 135 094417d3fe5ef941c9f7f5715a633f7d1dfebe41b001c2a47613de1c6e71d763 | 135 094417d3fe5ef941c9f7f5715a633f7d1dfebe41b001c2a47613de1c6e71d763 | identical |
| tails/bonhomme.svg | 9247 19798a5979b3e2a09ee4e2c3a32fdc06a45aeb2733eb1d8f9ad299e42971bbd3 | 9247 19798a5979b3e2a09ee4e2c3a32fdc06a45aeb2733eb1d8f9ad299e42971bbd3 | identical |
| tails/bull.svg | 390 e0b3f913ae4b0c432af231b1f6e25252d17dd92a47d2ad77c86022ace3e65b3a | 390 e0b3f913ae4b0c432af231b1f6e25252d17dd92a47d2ad77c86022ace3e65b3a | identical |
| tails/cat.svg | 396 551d6ba2344390c867213c225b2a97097ff7a9f89011610f953022e3dfb96792 | 396 551d6ba2344390c867213c225b2a97097ff7a9f89011610f953022e3dfb96792 | identical |
| tails/chef.svg | 2269 9faf842618a6aaf61d688e988dbfce0bcd06d3c15ecd1b20e2472c2d321509a9 | 2269 9faf842618a6aaf61d688e988dbfce0bcd06d3c15ecd1b20e2472c2d321509a9 | identical |
| tails/chicken.svg | 393 bda95264de6ff9c2f2cdb139a5364b99b8fac564ed74d4e7554c482fda50cd6c | 393 bda95264de6ff9c2f2cdb139a5364b99b8fac564ed74d4e7554c482fda50cd6c | identical |
| tails/clean-sweep.svg | — | 402 96e50c41ff8295bd4162454f51fd12d31c92e4f199db0d170dc199f3736d53b1 | vendor-only |
| tails/coffee.svg | 3195 574c39f92e286d6e79ce82ec54da1f4222b73b482a4e509e1428c7b0bba7523d | 3195 574c39f92e286d6e79ce82ec54da1f4222b73b482a4e509e1428c7b0bba7523d | identical |
| tails/comet.svg | 384 5e88be133587a2563852d51036778b6270ea0d7a4ae3db81bb6402801e0b13aa | 384 5e88be133587a2563852d51036778b6270ea0d7a4ae3db81bb6402801e0b13aa | identical |
| tails/cosmic-horror.svg | 2303 1a1ddf952c77df03b771c029fea9b4597909327376fe8db6ab16c57a13c3a061 | 2303 1a1ddf952c77df03b771c029fea9b4597909327376fe8db6ab16c57a13c3a061 | identical |
| tails/crystal-power.svg | 2000 2a21baa4a23f45abba546efd51979df39c1c33fd3bc8a6e77a2950e02008a6b7 | 2000 2a21baa4a23f45abba546efd51979df39c1c33fd3bc8a6e77a2950e02008a6b7 | identical |
| tails/curled.svg | 402 96e50c41ff8295bd4162454f51fd12d31c92e4f199db0d170dc199f3736d53b1 | 402 96e50c41ff8295bd4162454f51fd12d31c92e4f199db0d170dc199f3736d53b1 | identical |
| tails/default.svg | 123 c258b26c9297c3385652f8f0f35000f4f4100f23b9d30c0d07e82477792dd4b2 | 123 c258b26c9297c3385652f8f0f35000f4f4100f23b9d30c0d07e82477792dd4b2 | identical |
| tails/do-sammy.svg | 630 b20ec9bbe3cad86ee461d9a000997240e6d082b5985ab5eefc5027f4f4780944 | 630 b20ec9bbe3cad86ee461d9a000997240e6d082b5985ab5eefc5027f4f4780944 | identical |
| tails/double-kill.svg | — | 148 fa73a82af3aaa4f731cb4b5acade502c3c9404536fe194a0389bad9940007267 | vendor-only |
| tails/dragon.svg | 1424 a8aad707867fefde4d82d96a32e1ba775d30358ec23f714a3aae7f16231c7ae3 | 1424 a8aad707867fefde4d82d96a32e1ba775d30358ec23f714a3aae7f16231c7ae3 | identical |
| tails/duck.svg | 569 2f39acbe8c068df1dde3866fb34cf801ca2f0fe9ebf68811c69db210920cacdc | 569 2f39acbe8c068df1dde3866fb34cf801ca2f0fe9ebf68811c69db210920cacdc | identical |
| tails/egg.svg | 620 65d0bb7edd57529f75e54e0d510ae609e1b0fd3dcd76881fac1ef1613205b074 | 620 65d0bb7edd57529f75e54e0d510ae609e1b0fd3dcd76881fac1ef1613205b074 | identical |
| tails/empty.svg | 80 93f18d455a6ec259982d66da45350f349baf22afbe84341fa655ddee50bad4db | — | bucket-only |
| tails/fat-rattle.svg | 270 1271dce43a25e4d1649d8edf6ba4300a5085187615dbb3cfaa8f166d8287c5d8 | 270 1271dce43a25e4d1649d8edf6ba4300a5085187615dbb3cfaa8f166d8287c5d8 | identical |
| tails/ferret.svg | 360 a1b5c3a2f9d7185c0e1f2b79ab4a4813110602c651d03318c6cb8420b18383ab | 360 a1b5c3a2f9d7185c0e1f2b79ab4a4813110602c651d03318c6cb8420b18383ab | identical |
| tails/fish.svg | 271 b92c4cd7f449e0dd4e4eb824644ef6a72c211882a143e12ac3d56ecaff575956 | 271 b92c4cd7f449e0dd4e4eb824644ef6a72c211882a143e12ac3d56ecaff575956 | identical |
| tails/flake.svg | 10741 78355588755055a3c751862ead047b71b41906399f07a3a17ce0e29f3a13e77e | 10741 78355588755055a3c751862ead047b71b41906399f07a3a17ce0e29f3a13e77e | identical |
| tails/flame.svg | 474 514acb05f11aa2833ff8a6f4e8e40e4b5f8ce8e72d9b552db4ba69bbcb55c933 | 474 514acb05f11aa2833ff8a6f4e8e40e4b5f8ce8e72d9b552db4ba69bbcb55c933 | identical |
| tails/flytrap.svg | 1878 cb2a2b54c6ef40dd472c9f180a7495e46575883a551e7e2e3d3f7b06a90364c9 | 1878 cb2a2b54c6ef40dd472c9f180a7495e46575883a551e7e2e3d3f7b06a90364c9 | identical |
| tails/football.svg | 569 c7e92f162e66fc6b57587da592abd625b658091f32a8c28b21375d2c17d7557f | 569 c7e92f162e66fc6b57587da592abd625b658091f32a8c28b21375d2c17d7557f | identical |
| tails/freckled.svg | 289 28acefbd5576085030a599eccaa7e9fdcf56b4b512bff0b6fce28c901c8329f0 | 289 28acefbd5576085030a599eccaa7e9fdcf56b4b512bff0b6fce28c901c8329f0 | identical |
| tails/gauge.svg | 1781 2c4fb8dc26d8181edd4be71021f565e23d6a5b12eea81a88c059e348c7b6e46e | 1781 2c4fb8dc26d8181edd4be71021f565e23d6a5b12eea81a88c059e348c7b6e46e | identical |
| tails/ghost.svg | 317 6c87340231a2d0f5dde5333ff812d53fc7f2345adc6f89bd526256ce266dbc53 | 317 6c87340231a2d0f5dde5333ff812d53fc7f2345adc6f89bd526256ce266dbc53 | identical |
| tails/giant-slayer.svg | — | 608 7836352b96504964363bc7091fa19b16a6c8327443c3d38eadde1d50814376d6 | vendor-only |
| tails/goldfish.svg | 810 c62dbb5a4829249be09fc084787c225a241ae616ce580abb8b064256225ce36b | 810 c62dbb5a4829249be09fc084787c225a241ae616ce580abb8b064256225ce36b | identical |
| tails/guitar.svg | 1296 9d0bb17e7a268536246a97fcf450cb5b82bc20ce70e8f7d7e9b7de6811f313f2 | 1296 9d0bb17e7a268536246a97fcf450cb5b82bc20ce70e8f7d7e9b7de6811f313f2 | identical |
| tails/hook.svg | 148 fa73a82af3aaa4f731cb4b5acade502c3c9404536fe194a0389bad9940007267 | 148 fa73a82af3aaa4f731cb4b5acade502c3c9404536fe194a0389bad9940007267 | identical |
| tails/horse.svg | 492 c6eeeade524d50da6a5a011f9c4d70fb38c62de5c4d48c317e721ff615959df3 | 492 c6eeeade524d50da6a5a011f9c4d70fb38c62de5c4d48c317e721ff615959df3 | identical |
| tails/hydra.svg | 637 5a80c0bc78ace2cfea6ed559bb48c96737d25d3b375e291627e59f10deecac3a | 637 5a80c0bc78ace2cfea6ed559bb48c96737d25d3b375e291627e59f10deecac3a | identical |
| tails/ice-skate.svg | 1170 b5b3c337366bab3a3fb72ef7e90ebdd9c630fd8c3c593b385fb28aae76e554e1 | 1170 b5b3c337366bab3a3fb72ef7e90ebdd9c630fd8c3c593b385fb28aae76e554e1 | identical |
| tails/iguana.svg | 643 c378da5a3082435dbad6a07adfbe09b2d54e4b095c559f7d8b20b3986c7db28a | 643 c378da5a3082435dbad6a07adfbe09b2d54e4b095c559f7d8b20b3986c7db28a | identical |
| tails/ion.svg | 914 9f6038f2e644d7684d2ea4650867ebb764038b6ceefd44241652e38831ace1b3 | 914 9f6038f2e644d7684d2ea4650867ebb764038b6ceefd44241652e38831ace1b3 | identical |
| tails/judge.svg | 4152 aad5d27151a8192731f28dc4f124681620e167fc4ccedd25487fc576c645a80a | 4152 aad5d27151a8192731f28dc4f124681620e167fc4ccedd25487fc576c645a80a | identical |
| tails/ladybug.svg | 763 369c1ba7318b4627be6eab9b393eec58b6a78b5d38933b44c711953062acbe96 | 763 369c1ba7318b4627be6eab9b393eec58b6a78b5d38933b44c711953062acbe96 | identical |
| tails/leaf.svg | 437 321a1d6e9997e2b7a73189e7c2a7610f34964b40ffc8c225c5349214192baa8c | 437 321a1d6e9997e2b7a73189e7c2a7610f34964b40ffc8c225c5349214192baa8c | identical |
| tails/max-snake.svg | — | 270 1271dce43a25e4d1649d8edf6ba4300a5085187615dbb3cfaa8f166d8287c5d8 | vendor-only |
| tails/missile.svg | 480 ac12a12b755625cbf49483b6509f13394300a6ddc6ea9da26f95f8531628b077 | 480 ac12a12b755625cbf49483b6509f13394300a6ddc6ea9da26f95f8531628b077 | identical |
| tails/mlh-gene.svg | 1946 06efd19df054d469f7dae5fd4514be5717b1f6a0d63a4b608af942d971a762a3 | 1946 06efd19df054d469f7dae5fd4514be5717b1f6a0d63a4b608af942d971a762a3 | identical |
| tails/monkey.svg | 586 8bf688461cbbb56cb50e5b9d693f78b64b89c3f1a87b5444a7e8e078181d1edb | 586 8bf688461cbbb56cb50e5b9d693f78b64b89c3f1a87b5444a7e8e078181d1edb | identical |
| tails/mouse.svg | 1442 4759c960a01be0707cb91ae255670242d1a4c25fcdac7ae8c99e0b7246c96bb5 | 1442 4759c960a01be0707cb91ae255670242d1a4c25fcdac7ae8c99e0b7246c96bb5 | identical |
| tails/mystic-moon.svg | 319 afbce64c186495b988fdb32df7462fa5d6cc6c88496e33ad9d121e24cc8515fc | 319 afbce64c186495b988fdb32df7462fa5d6cc6c88496e33ad9d121e24cc8515fc | identical |
| tails/nightcap.svg | 405 acc29594eb4b0b589ed7ecde97ef6d312fa2289a1106930aa0064ff3f542479e | 405 acc29594eb4b0b589ed7ecde97ef6d312fa2289a1106930aa0064ff3f542479e | identical |
| tails/nr-booster.svg | 1272 c8c51a41f73c17a482871f08f0896b1d129f1110093d2bbccabbe3251131b3be | 1272 c8c51a41f73c17a482871f08f0896b1d129f1110093d2bbccabbe3251131b3be | identical |
| tails/offroad.svg | 734 f9153c971149516c1729a44466a3daf3608d8ec796489a7af60bbc1d8bafc9ae | 734 f9153c971149516c1729a44466a3daf3608d8ec796489a7af60bbc1d8bafc9ae | identical |
| tails/perfect-frame.svg | — | 115 0d01b2273156a41b421bae03d83f3542dfe20d8d29e0d8b13dde4cb662360875 | vendor-only |
| tails/pig.svg | 1148 74188d8e8d2c13f80b315213827bb0422573c3e0c50c3a62deaf0a4b8e9da6c3 | 1148 74188d8e8d2c13f80b315213827bb0422573c3e0c50c3a62deaf0a4b8e9da6c3 | identical |
| tails/pirate-special.svg | 4628 94df3d25a62d70ed7a039ce8de2bad6e231f2fa26d06b2e5016376b00c21e198 | 4628 94df3d25a62d70ed7a039ce8de2bad6e231f2fa26d06b2e5016376b00c21e198 | identical |
| tails/pirate.svg | 2483 458aea64f18cc44773893416b39a52e41169bc7cd8cbdfb8bd97716cb2e193d7 | 2483 458aea64f18cc44773893416b39a52e41169bc7cd8cbdfb8bd97716cb2e193d7 | identical |
| tails/pixel-round.svg | 264 9ea62ca7667fe32e6363c0e6a844e0d5cdaa22e0718537194e5de46f99e5e716 | 264 9ea62ca7667fe32e6363c0e6a844e0d5cdaa22e0718537194e5de46f99e5e716 | identical |
| tails/pixel.svg | 167 60f0999d59227cc090b90adb41028442105d90005fa5ca685e2b8feb3558a981 | 167 60f0999d59227cc090b90adb41028442105d90005fa5ca685e2b8feb3558a981 | identical |
| tails/pop-star.svg | 558 5a01bd1414dbd238ba19e9dea9e19c37aa35c21ad4dab38d1a3aced6d381c5e6 | 558 5a01bd1414dbd238ba19e9dea9e19c37aa35c21ad4dab38d1a3aced6d381c5e6 | identical |
| tails/present.svg | 3332 a26cddcb56117d1352ed864f193d59e2f74e56482493e83580be8fc8939e05ea | 3332 a26cddcb56117d1352ed864f193d59e2f74e56482493e83580be8fc8939e05ea | identical |
| tails/pruzze-special.svg | 5180 f3c88e160a6c7f53c2f9c1264f53475ad5c04a40162535d6e249dad46b1d33da | — | bucket-only |
| tails/pumpkin.svg | 1786 ab8a6d1815eefcd9078e2646271b3c9399cfc3c619ecec2961c9da684bd32527 | 1786 ab8a6d1815eefcd9078e2646271b3c9399cfc3c619ecec2961c9da684bd32527 | identical |
| tails/queen.svg | 1351 cf92549e14795d3dfb937dbe4a071f3b802d3e9fb52089b04c2fd3c2b0a1aad9 | 1351 cf92549e14795d3dfb937dbe4a071f3b802d3e9fb52089b04c2fd3c2b0a1aad9 | identical |
| tails/rattle.svg | 365 8ceb1720fb4d3bf5460da0be9947565b11f31fc0e776794f79c42468394d49f9 | 365 8ceb1720fb4d3bf5460da0be9947565b11f31fc0e776794f79c42468394d49f9 | identical |
| tails/rbc-necktie.svg | 327 6568f22b950dd7ed7859e27969ae463d3f1f78bffaf6d88ae2ea5a88c92c6556 | 327 6568f22b950dd7ed7859e27969ae463d3f1f78bffaf6d88ae2ea5a88c92c6556 | identical |
| tails/replit-notmark.svg | 1551 9546a083b1b069e0565d7f5bd5a606369bb3a41236a040d071eb34e55c0ca109 | 1551 9546a083b1b069e0565d7f5bd5a606369bb3a41236a040d071eb34e55c0ca109 | identical |
| tails/rocket.svg | 504 1cf9e42010a5da9c13255be107532bc660bcb40eb9b6a09064ca7da03ebdcc31 | 504 1cf9e42010a5da9c13255be107532bc660bcb40eb9b6a09064ca7da03ebdcc31 | identical |
| tails/rose.svg | 4357 85481f3faeb41b29bee4f22a495f53a8f7a2e5cc4b3c6d7b304888fa2e99291d | 4357 85481f3faeb41b29bee4f22a495f53a8f7a2e5cc4b3c6d7b304888fa2e99291d | identical |
| tails/round-bum.svg | 174 4b08372274eadf18a6b742474e99121a498e61f24168c22ef716088cff524d57 | 174 4b08372274eadf18a6b742474e99121a498e61f24168c22ef716088cff524d57 | identical |
| tails/sharp.svg | 115 0d01b2273156a41b421bae03d83f3542dfe20d8d29e0d8b13dde4cb662360875 | 115 0d01b2273156a41b421bae03d83f3542dfe20d8d29e0d8b13dde4cb662360875 | identical |
| tails/shiny.svg | 213 dc5e2d402d9a31f0934826ee117ec65cbc8afbae8950f9fca4a779a4a497e30a | 213 dc5e2d402d9a31f0934826ee117ec65cbc8afbae8950f9fca4a779a4a497e30a | identical |
| tails/skinny-jeans.svg | 912 ef16c4578c4468fb8e40708cfbd86927d83f6dc1d71a6004449d4634f03220c3 | 912 ef16c4578c4468fb8e40708cfbd86927d83f6dc1d71a6004449d4634f03220c3 | identical |
| tails/skinny.svg | 551 ceea31532b9d49a84bffc0462d77420453dd5da7efddc2cd217facb72d6d853d | 551 ceea31532b9d49a84bffc0462d77420453dd5da7efddc2cd217facb72d6d853d | identical |
| tails/small-rattle.svg | 608 7836352b96504964363bc7091fa19b16a6c8327443c3d38eadde1d50814376d6 | 608 7836352b96504964363bc7091fa19b16a6c8327443c3d38eadde1d50814376d6 | identical |
| tails/snail.svg | 795 188c11afd48cff4db171b7eee204c2dabcc93956f9656e286f2fa490c5879173 | 795 188c11afd48cff4db171b7eee204c2dabcc93956f9656e286f2fa490c5879173 | identical |
| tails/submarine.svg | 930 a9f5f8c55effaa37220c7de488f05bc54c041c68b4a8e3042d6e920bb35ba469 | 930 a9f5f8c55effaa37220c7de488f05bc54c041c68b4a8e3042d6e920bb35ba469 | identical |
| tails/subway.svg | 1589 9b75d32e331e3f6cad3f7ac696dc46b12f8cdcc95265d2233890ceab8b736a17 | 1589 9b75d32e331e3f6cad3f7ac696dc46b12f8cdcc95265d2233890ceab8b736a17 | identical |
| tails/survive-box.svg | — | 135 094417d3fe5ef941c9f7f5715a633f7d1dfebe41b001c2a47613de1c6e71d763 | vendor-only |
| tails/swirl.svg | 265 6133805a8a644b49ccdcac6030bb070c634608b21e46548a26c6b7ffb0908600 | 265 6133805a8a644b49ccdcac6030bb070c634608b21e46548a26c6b7ffb0908600 | identical |
| tails/swoop.svg | 169 26cbe439f0b6712fe1c9de3ba1afdec210d02e46f0decaf3c8b969f30e272cb1 | 169 26cbe439f0b6712fe1c9de3ba1afdec210d02e46f0decaf3c8b969f30e272cb1 | identical |
| tails/test-mlh-giraffe-tail.svg | 1226 ee3f1fbbdb77f299bde6903d7ccfd8511a85c838f815e17e60b20c68da38a904 | — | bucket-only |
| tails/test-mlh-giraffe.svg | 1668 771abdcaa5ce9d7af85fa8a5471b0350f4d21808197ff03d59484802b527bbb0 | — | bucket-only |
| tails/tiger-tail.svg | 2959 18d6032483547ea1c7a49e47d1c82059418d1270ecb3503e700d0e9248cee3e7 | 2959 18d6032483547ea1c7a49e47d1c82059418d1270ecb3503e700d0e9248cee3e7 | identical |
| tails/tire.svg | 236 e05e279c1e4ed21f7335fa536cdf3800f12246613ea37d67c79c487d03e96c9d | 236 e05e279c1e4ed21f7335fa536cdf3800f12246613ea37d67c79c487d03e96c9d | identical |
| tails/train.svg | 1777 3f1036398bb0245cf9bb128d86db75e408b42e6990d8620bb05d38aacc0a1a40 | 1777 3f1036398bb0245cf9bb128d86db75e408b42e6990d8620bb05d38aacc0a1a40 | identical |
| tails/turtle.svg | 1811 82cac7de3e6ec64b3fd30e80e1157e2f6b35f6d13de35fe4ccef1f81a1fd4434 | 1811 82cac7de3e6ec64b3fd30e80e1157e2f6b35f6d13de35fe4ccef1f81a1fd4434 | identical |
| tails/virus.svg | 1157 aa96658acbda8eadda5d2e65d7cfe3de4ca6e62d1cb26d2d01070e55c8598d48 | 1157 aa96658acbda8eadda5d2e65d7cfe3de4ca6e62d1cb26d2d01070e55c8598d48 | identical |
| tails/wave.svg | 484 9478f1c8e8551d3691ad24cd9c177c19827a7db0639fd284aa5bad1b04ff02d9 | 484 9478f1c8e8551d3691ad24cd9c177c19827a7db0639fd284aa5bad1b04ff02d9 | identical |
| tails/weight.svg | 787 7c1cfc5cddc3797b246d938c78198d93adb08ba0eac727bba68b2c90095f412e | 787 7c1cfc5cddc3797b246d938c78198d93adb08ba0eac727bba68b2c90095f412e | identical |
