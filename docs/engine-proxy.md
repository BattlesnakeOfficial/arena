# Engine proxy (Rust, DEV-1943)

The regional engine proxy — the hop arena's `snake_client` calls for
us-east4 / europe-west4 snakes — as a Rust service we own, built on
[cja](https://github.com/coreyja/cja). Replaces the Go proxy
(`conflictserpent/engine proxy_server`, source `BattlesnakeOfficial/engine`
`src/proxy/`). Crate: `engine-proxy/` in this workspace; binary is named
`engine` with a `proxy_server` subcommand, so the infrastructure#51 bootstrap
line runs unchanged:

```
docker run ... --entrypoint engine ${image} proxy_server
```

The Go image resolves `--entrypoint engine` via `/bin/engine`; ours installs
at `/usr/local/bin/engine` (distroless `PATH` includes `/usr/local/bin` —
exercised by the CI smoke and the local bootstrap check).

Design references: DEV-1614 (instance churn dropping in-flight moves — the
per-request log line below is the missing evidence), DEV-1499 item 2
(`MaxIdleConnsPerHost: 2` handshake storms — the pool default here is 8/host),
DEV-1946 (proxy-fault retry).

## Wire protocol

Unchanged from the Go proxy; pinned on both sides by
`server/src/snake_client_contract_tests.rs` (22 cases through arena's real
`request_move_routed` / `request_info_routed` paths) and
`engine-proxy/tests/proxy_contract.rs`. The same arena suite runs against the
Go image with `ENGINE_PROXY_GO_TARGET=docker://<image>` — locally, via
`engine-proxy/scripts/go-contract.sh`; it is not a CI job because the Go
source repo is private with no public image and CI may not gain secrets
(coordinator decision, PR #277 round 1)
to keep the two pinned to one contract during the canary.

### Request (arena → proxy)

Same method and body as the snake call, sent to the proxy base URL with:

| header | behavior |
|---|---|
| `X-Request-URI: <snake url>` | target of the forwarded request; path/query/fragment preserved |
| `X-Battlesnake-Timeout-Ms: <ms>` | hard wall-clock budget (see below); absent ⇒ 1000ms; unparseable ⇒ 400; parsed value clamped to `[0, ENGINE_PROXY_MAX_TIMEOUT_MS]` |
| `X-Proxy-Authorization: token <secret>` | auth; `Proxy-Authorization` accepted as fallback (X- wins even when wrong — Go parity) |

- **Auth is checked first**, before URI/timeout validation (Go order).
- The scheme token must equal `token` **case-sensitively** (Go parity);
  secret compared constant-time (`subtle`).
- Failure ⇒ **407, empty body, no latency header** — arena's
  `classify_proxy_response` keys the direct-retry on exactly that shape.
- Malformed (missing URI, non-http(s) scheme, bad timeout header) ⇒ 400.
- Control headers never reach the snake: both auth headers, `X-Request-URI`,
  `X-Battlesnake-Timeout-Ms`, `X-Forwarded-For`, plus hop-by-hop headers.
- User-Agent is forwarded verbatim; when the caller sends none, **no** UA
  header is sent (matches Go's blank-set suppression).
- Request bodies are buffered, capped at `ENGINE_PROXY_BODY_CAP_BYTES` (413
  when exceeded). Oversized/stalled uploads fall under the same budget: a
  client that sends headers then stalls gets 504 `1:` *before* anything is
  forwarded.

### The budget (one deadline, three phases)

`X-Battlesnake-Timeout-Ms` is one wall-clock deadline computed at handler
entry (after the 407/400 fast paths), covering:

1. **request_body** — buffering the inbound request body;
2. **headers** — connect + request write + snake response headers;
3. **body** — streaming the snake's response body (a `DeadlineBody` wrapper
   aborts the connection past the deadline).

Phase-split consequences (arena-visible):

- **Pre-headers timeout ⇒ 504 + `X-Battlesnake-Latency-Ms` +
  `X-Battlesnake-Server-Error: 1:A response was not received before the timeout`**
  — arena maps this to `SnakeTransportFailure { timed_out: true }` → fallback
  move, `timed_out: true`.
- **After a 200 status line has been forwarded, no 504 can follow** — the
  body-phase abort kills the connection; arena's `read_body_capped` fails
  inside `execute_proxy` ⇒ `ProxyCall::Fault { kind: "transport" }`. Since
  DEV-1946 (#276) arena treats that as a proxy fault and retries the move
  **directly** with the snake's full fresh timeout — the turn carries the
  direct call's real result (its move, latency, and status), never the
  fallback. Pre-DEV-1946 the same abort produced a fallback move with
  `timed_out: false`, `latency_ms: None`; the proxy's behavior is unchanged,
  only arena's recovery differs. Both legs (the abort and the 504 above)
  complete before arena's local guard (`timeout + 300ms` transit margin), so
  the retry still gets a full budget. Contract case 17b pins this end to
  end: the stall snake accepts exactly two connections (proxied, aborted;
  then the direct retry) and the turn ends with the direct move.

### Response (proxy → arena)

- Snake status, headers, and body pass through unchanged (407/500/504 from
  the *snake* keep the latency header and carry no server-error header —
  they are `SnakeResponse`s, not proxy faults).
- `X-Battlesnake-Latency-Ms`: whole ms elapsed at response headers, on
  success *and* 502/504 (never on 407).
- `X-Battlesnake-Timing-Ms`: Go's format
  `dns=%.3f connect=%.3f tls=%.3f client_headers=%.3f client_body=%.3f first_byte=%.3f total=%.3f`;
  dns/connect/tls are zero on pooled reuse (a first-use flag on the pooled
  connection, immune to hyper-util's checkout-vs-dial race). Success/snake
  status responses only.
- On snake transport failure: **504** for timeout-class, **502** otherwise,
  with `X-Battlesnake-Server-Error: "<code>:<message>"` (Go's exact strings):
  `1` timeout, `2` dns, `3` connect, `4` tls, `5` read body, `0` unknown.
- Declared oversized response (`Content-Length` > cap) ⇒ 502 + `5:` *before*
  headers are forwarded — arena gets a classifiable transport failure instead
  of a truncated 200 (deliberate improvement over Go). Streamed/chunked
  bodies past the cap abort the connection (`engine_proxy_body_aborts_total`).

### Redirects

The proxy passes a snake's 3xx and its `Location` through unchanged, and
Arena's proxied clients don't follow it. The request is addressed to the proxy,
so following the snake's redirect would bypass it: the answer wouldn't come
from the snake's region and would have no measured latency. A 301, 302, 303, 307
or 308 with a `Location` counts as a redirect. What happens next depends on the
call:

- **Move, start and end** are made once more directly, and the direct client
  follows redirects. The original host therefore receives the POST twice, which
  is accepted because a host that only redirects does nothing with it.
- **Info** gives no customizations.
- **Test Snake and health sweeps** report the snake's health as unknown, which
  doesn't count as the snake's failure.
- **Compare regions** shows the region as failed, with the redirect's HTTP
  status.

Owners should register the final URL, so that every call goes through the proxy.

### Other endpoints

- `GET /healthz/alive` → 200 `alive`; 503 only if all `HEALTH_CHECK_URLS`
  fail. `GET /healthz/ready` → 200 `ready`.
- `GET /version` → `APP_VERSION` (`unknown` when unset).
- `GET /metrics` → prometheus text; `Authorization: token <secret>` required
  (401 + `WWW-Authenticate: token` otherwise) — deliberately a different
  header/status from the data path.

## Config (env)

| key | default | meaning |
|---|---|---|
| `PORT` | 8080 | listen port (cja) |
| `BATTLESNAKE_PROXY_AUTH_TOKEN` | *required* | proxy auth secret; absent ⇒ exit 1 (like Go) |
| `APP_VERSION` | `unknown` | served at `/version` |
| `HEALTH_CHECK_URLS` | — | optional comma-separated upstream probes for `/healthz/alive` |
| `ENGINE_PROXY_POOL_IDLE_PER_HOST` | 8 | idle connections per host (Go's bug was 2) |
| `ENGINE_PROXY_POOL_IDLE_TIMEOUT_SECS` | 90 | matches Go's `IdleConnTimeout` |
| `ENGINE_PROXY_BODY_CAP_BYTES` | 1048576 | request *and* response body cap |
| `ENGINE_PROXY_MAX_TIMEOUT_MS` | 10000 | clamp for the client-supplied budget |
| `ENGINE_PROXY_DIAL_TIMEOUT_MS` | 10000 | overall cap on one connector call: DNS + connect race + TLS handshake (raise with MAX_TIMEOUT_MS; 1–3600000, else boot fails) |
| `ENGINE_PROXY_EXTRA_CA` | — | additional CA PEM path (rustls, ALPN h2+http/1.1) |
| `RUST_LOG` | baked (below) | see the log-shape section |
| `JSON_LOGS` | 1 (baked) | JSON stdout logs |
| `CJA_SHUTDOWN_JOB_DRAIN_SECS` / `CJA_SHUTDOWN_EXIT_GRACE_SECS` | 1 / 3 (baked) | drain budget 4s < docker stop's 10s SIGKILL |
| `EYES_ORG_ID` / `EYES_APP_ID` / `EYES_URL` | — | Eyes telemetry wiring (cja layer) |

## Connections

hyper-util legacy client over a hand-rolled timed connector (reqwest exposes
no dns/connect/TLS phase timing, and `X-Battlesnake-Timing-Ms` needs it):

- DNS via `tokio::net::lookup_host`, sorted IPv4-first, then a staggered
  connect race (RFC 8305 style, 250ms stagger — Go uses 300ms DualStack):
  first success wins, losers are dropped. **No per-attempt timeout** — distant
  IPv4-only snakes (RTT ~200-250ms) and lost SYNs (kernel retry ~1s) connect
  fine, as with Go. Attempts are bounded by the request deadline (on-path
  dials) and `ENGINE_PROXY_DIAL_TIMEOUT_MS` (background dials).
- `fresh_connection` in the log line = this request was the first to *use*
  the connection (an `AtomicBool` on the pooled connection). A fresh
  connection with `connect_ms`/`tls_ms` ≈ 0 means a background dial (pool
  checkout-vs-dial race) landed idle and this request picked it up — the
  handshake wasn't on this request's critical path.
- h2 offered via ALPN, matching Go's `ForceAttemptHTTP2`. No pre-warming:
  on EC2 the process is long-lived (the 300-500 swaps/day was Cloud Run
  churn); a deploy costs one handshake per host, absorbed by arena's
  fallback, and measured by the load check's mock-side accept counters.
- Env proxies (`HTTPS_PROXY` etc.) are deliberately ignored — same as the Go
  proxy.

## Logs: exactly one line per request

Every proxied request emits exactly one structured line (INFO, target
`engine_proxy`, message `proxied request`):

```
host=127.0.0.1:33601 scheme=http method=POST outcome=transport:connect status=502
timeout_ms=500 error="tcp connect error: 127.0.0.1:33601 (connection refused)"
dns_ms=0.0 connect_ms=0.0 tls_ms=0.0 client_headers_ms=0.0
client_body_ms=0.0 first_byte_ms=0.0 total_ms=0.2 fresh_connection=false
process_age_secs=8
```

(with `JSON_LOGS=1`, the same fields as JSON — `"outcome":"transport:connect"`, …)

- `host` is `host[:port]` only — userinfo (`user:pass@`) and any
  `?token=`-style query are stripped by `redact_host_or_url` before the
  line is written (snake URLs are user-supplied; pinned by
  `userinfo_credentials_in_snake_url_are_never_logged`).
  `timeout_path_never_logs_url_credentials`, `connect_failure_path_never_logs_url_credentials`
  and `encoded_userinfo_and_query_secrets_never_logged` check that request lines
  and the transport DEBUG event omit userinfo and query secrets, including
  encoded userinfo (Hyper’s connection refusal contains no URL, so `logging.rs`
  unit tests cover URL stripping from error text).
- `error` carries the redacted transport-failure detail on failed requests
  (empty otherwise) — failed requests stay **one-line events**: the
  standalone failure WARNs are DEBUG-level and dropped by the production
  filter.
- `outcome` ∈ `success`, `timeout:request_body|headers|body`,
  `transport:dns|connect|tls|read_body|unknown`, `auth`, `malformed`,
  `request_body_too_large`, `aborted:<reason>`, `client_cancelled`,
  `shutdown_aborted`, plus the snake status for pass-throughs.
- `client_cancelled` fires from a drop guard when the caller disconnects
  before a terminal outcome (arena's local guard killing the handler mid-await,
  mid-upload, mid-body) — **the evidence class DEV-1614 has been missing**.
  `shutdown_aborted` labels aborts after the Supervisor's shutdown token
  fires. Label caveats: a client that cancels on its own during the ≤4s drain
  window is labelled `shutdown_aborted` (the token never resets; the reverse
  mislabel is impossible); a handler *panic* unwinds through Drop and
  mislabels as `client_cancelled` — the CatchPanicLayer response (500 +
  `X-Battlesnake-Server-Error: 0:An unknown error occurred`) and its
  `tower_http::catch_panic` ERROR line still identify it.
- Hosts are logged host[:port] only — snake URLs can carry `?token=`; all
  URL-bearing strings go through redaction before logging. Auth failures log
  only "bad or missing proxy auth" (the Go proxy logs the presented secret).

### The baked RUST_LOG (why one line holds in production)

cja's `prepare_routes` attaches a TraceLayer whose default filter
(`info,engine_proxy=trace,tower_http=debug`) prints 2-3 lines per request
plus an ERROR on every passed-through snake 5xx. The image bakes:

```
ENV RUST_LOG=info,cja::server::trace=warn,tower_http=off,tower_http::catch_panic=error
```

so the `engine_proxy` request line is the only per-request stdout record
(~1 line/request, ~2M/day/region) — except CatchPanicLayer's ERROR, kept by
longest-prefix (it is the panic evidence). **Caveat:** docker `--env-file`/`-e`
beats image `ENV` — never add `RUST_LOG` to `/run/engine-proxy.env`; it would
silently restore the noisy default. The CI smoke asserts the shape (exactly
one `proxied request` line per probe, zero `tower_http`/`cja::server::trace`
lines) and proves the check discriminates with a `-e RUST_LOG=info` mutation
run that must fail it.

## Metrics (`/metrics`, token-gated)

`engine_proxy_requests_total{outcome}` (all outcomes, including the drop-guard
ones), `engine_proxy_snake_status_total{class}`, `engine_proxy_request_duration_ms`
(histogram), `engine_proxy_tls_handshake_ms` (histogram),
`engine_proxy_connections_total` (every connector dial — can exceed the
fresh-labelled-request count, see `fresh_connection` above),
`engine_proxy_body_aborts_total{reason}`, `engine_proxy_process_start_time_seconds`.

## Shutdown

SIGTERM ⇒ cja's `Supervisor` cancels its token ⇒ `run_server_until`'s graceful
shutdown stops accepting and drains in-flight requests; stragglers are
aborted at 4s (drain 1s + grace 3s, both baked) — under the 10s
`docker stop` SIGKILL default in the infrastructure module. Requests whose
budget exceeds 4s are aborted and logged `shutdown_aborted`. The
`drain-check.sh` script asserts a slow in-flight request is drained or
deadline-aborted (and logged), not just that the process exits.

## Sizing / build

- Builder `rust:1.99-bookworm`, runtime `gcr.io/distroless/cc-debian12`
  (glibc 2.36 both — never drop `-bookworm`), non-root `nonroot:nonroot`,
  no shell, `webpki-roots` for TLS. Stripped binary ~13 MB (amd64); image
  size recorded by the CI `image` job.
- cja links `sqlx`/`tower-cookies` unconditionally (feature-gating upstream
  is a recorded follow-up); the proxy itself constructs no pool — DB-less at
  runtime, proven by the CI smoke which sets no `DATABASE_URL`.
- `prometheus = { default-features = false }` (text encoder only; defaults
  pull protobuf). No cargo-deny/audit gate exists in this repo to keep green;
  the lock diff from adding the crate is `prometheus` + `protobuf`-free deps
  only.

## Differences vs the Go proxy (decision log)

| behavior | Rust | Go | decision |
|---|---|---|---|
| gzip passthrough | no `Accept-Encoding` added, no decompression | transport may transparently decompress when caller sent no A-E | accepted (arena's direct path is identical) |
| request body cap | 413 past 1 MiB | none | accepted (budget still bounds the read) |
| declared oversized response | 502 + `5:` before forwarding headers | streams until the reader gives up | accepted (classifiable fault, not truncated 200) |
| request body | buffered ≤1 MiB under the budget | streamed copy under ctx deadline | accepted (snake payloads are small JSON) |
| auth-failure log | "bad or missing proxy auth" | logs the presented secret | accepted (token hygiene) |
| `token` scheme matching | case-sensitive | case-sensitive | parity |
| `client_headers`/`client_body` | body-wrapper approximation of httptrace | httptrace callbacks | accepted (near-zero for buffered JSON) |
| metrics series | prometheus text at `/metrics` | none | ours |
| `HEALTH_CHECK_URLS` | env | `--test-server` flag | identical runtime behavior (bootstrap passes none) |
| panic in handler | 500 + `0:` (CatchPanicLayer), panic logged at `tower_http::catch_panic`; **no latency header** — the hook has no request context | connection closed | accepted (better signal; arena classifies both as a proxy fault → direct retry, DEV-1946) |
| per-request INFO line | yes (this doc) | errors only | ours — the point of the rewrite |
| connect strategy | staggered race, no per-attempt cap, 250ms stagger | DualStack race, 300ms fallback, 30s dialer | same spirit, different mechanics |
| body-phase deadline abort | connection killed; arena sees a proxy transport fault and (DEV-1946) retries `/move` directly | same (ctx deadline) | match, not a diff |
| self-signed CA leaf cert | rejected (`CaUsedAsEndEntity` — webpki refuses CA certs as end entities) | accepted (Go's x509 tolerates it) | accepted — snakes needing `ENGINE_PROXY_EXTRA_CA` must present a proper CA+leaf chain, verified in the load check |
| empty-body success labeling | `outcome=success` via eager finish (hyper never polls a CL:0 body) | n/a | fixed during the load check (was mislabeled `client_cancelled`) |
| `getAlive` failing probes | answers as soon as every check has failed (does not wait out the 3s window) | no-op `break` in select loop | don't copy Go's bug |

The Go differential is a **local** check — `engine-proxy/scripts/go-contract.sh`
builds the Go image from a private local checkout at the pinned commit and
re-runs the full contract suite against it (`ENGINE_PROXY_GO_TARGET=…`,
`--network host`), printing the observation table for any row that drifts.
Last local run (2026-10-26, Go @ 808c248): all cases green; the single
observed diff is the declared-oversized-response row above (documented,
accepted). Not a CI job: the Go source repo is private, has no public image
(Docker Hub `conflictserpent` has zero public repos), and CI may not gain
secrets.

## Choosing a backend per snake

Each proxied region has several proxy **backends**, and each snake uses one of
them for a whole game (DEV-3550, `server/src/proxy_backend.rs`).

| region | backend | URL env var on Arena | seeded weight |
|---|---|---|---|
| `us-east4` | `cloud-run-us-east4` | `ENGINE_PROXY_US_EAST4_URL` (has a default) | 100 |
| `us-east4` | `aws-us-east-1` | `ENGINE_PROXY_AWS_US_EAST_1_URL` | 0 |
| `europe-west4` | `cloud-run-europe-west4` | `ENGINE_PROXY_EUROPE_WEST4_URL` (has a default) | 100 |
| `europe-west4` | `aws-eu-central-1` | `ENGINE_PROXY_AWS_EU_CENTRAL_1_URL` | 0 |

When a game starts, each snake in a proxied region gets a backend:

1. A pin wins, if its backend is in the snake's region, it hasn't ended, and
   the owner hasn't switched the snake to AWS (see "Pins that end").
2. Otherwise the region's weights decide, through a SHA-256 hash of the
   backend name and `battlesnake_id`. The same snake keeps the same backend
   until a weight changes, and raising one backend's weight only moves snakes
   onto it. Renaming a backend reshuffles its region's snakes.
3. If the chosen backend has no URL configured, the snake uses the region's
   Cloud Run backend. No other snake moves.

The result is saved in `game_battlesnakes.engine_proxy_backend` and carries the
game's info, start, move and end calls. A resumed game reads the saved value.
`direct` means the game calls the snake without a proxy. NULL is a row from
before `direct` was saved (DEV-3693), which can be either. Health probes use the
snake's current assignment. So do owner test runs, except that a snake with an
ending pin is tested without it. Compare regions uses the backend the snake
would get in each region, treats pins as owner test runs do, never falls back
to a direct call, and never follows a redirect, so that one call is one request
to the snake. `us-west1` snakes are always called directly.

URLs are env config on purpose: every request carries the shared proxy token,
so a database write must not be able to send it to a new host.

### Changing the split

- Changes apply to games that start afterwards. Running games keep their
  backend. No deploy is needed.
- Weights are relative. Keep each region's weights summing to 100, and change
  them in one statement.
- Swap only at 50/50, where it is the exact complement. If you swapped, leave
  `swapped` on while ramping from there to 100: turning it off earlier moves
  snakes back.
- Don't ramp during a deploy.

```sql
-- Check
SELECT b.*, r.swapped FROM engine_proxy_backends b JOIN engine_proxy_regions r USING (region) ORDER BY region, backend;

-- Pin one snake (the backend must be in the snake's region, or the pin is ignored).
-- ends_at: NULL never ends. This always overwrites the old end time and resets
-- the owner's switch and the emailed mark.
INSERT INTO engine_proxy_pins (battlesnake_id, backend, ends_at)
VALUES ('<battlesnake_id>', 'aws-us-east-1', NULL)
ON CONFLICT (battlesnake_id) DO UPDATE
SET backend = EXCLUDED.backend, ends_at = EXCLUDED.ends_at, created_at = now(),
    owner_on_aws = false, owner_notice_at = NULL, owner_notice_id = NULL;
-- Unpin
DELETE FROM engine_proxy_pins WHERE battlesnake_id = '<battlesnake_id>';

-- Ramp us-east4 to 10% AWS
UPDATE engine_proxy_backends SET weight = CASE backend WHEN 'aws-us-east-1' THEN 10 ELSE 90 END
WHERE region = 'us-east4';

-- Swap the halves (at 50/50)
UPDATE engine_proxy_regions SET swapped = NOT swapped WHERE region = 'us-east4';

-- Back out both regions, pins included
BEGIN;
UPDATE engine_proxy_backends SET weight = CASE WHEN backend LIKE 'cloud-run-%' THEN 100 ELSE 0 END;
UPDATE engine_proxy_regions SET swapped = false;
DELETE FROM engine_proxy_pins WHERE backend NOT LIKE 'cloud-run-%';
UPDATE engine_proxy_pins SET ends_at = NULL, owner_on_aws = false;
COMMIT;
```

The ramp statement assumes two backends in the region. With more, set each
one's weight.

The back-out clears end times, so no snake moves to AWS on its old date and no
owner is told that it will. An email that is still queued is dropped before it
is sent. Cloud Run pins that had already ended apply again, which is right for
a back-out. The emailed mark stays: to tell owners again after a later ramp,
use the resend statement below.

### Pins that end

A pin can have an end time, `ends_at` (DEV-3656). NULL means it never ends.
From `ends_at` on, new games, health probes and test runs ignore the pin, and
nobody has to run anything. Running games keep their backend.

A pin is **ending** if it has a future end time, holds the snake on its current
region's Cloud Run, and the snake would be on AWS without it. Retired and
deleted snakes don't count. The owner of a snake with an ending pin:

- sees a banner on the home page, My Snakes and the snake's profile,
- gets one email within 10 minutes,
- can move the snake to AWS and back until the end time (`owner_on_aws`),
- tests the snake on AWS with Test Snake, switched or not.

**Set an end time only once the region's weights are fully on AWS and its AWS
URL is set.** Before that nobody is told anything, but the pin still ends on
its date.

```sql
-- Pin to Cloud Run for one more week. The owner sees the banner right away and
-- gets an email within 10 minutes.
INSERT INTO engine_proxy_pins (battlesnake_id, backend, ends_at)
VALUES ('<battlesnake_id>', 'cloud-run-us-east4', now() + interval '7 days')
ON CONFLICT (battlesnake_id) DO UPDATE
SET backend = EXCLUDED.backend, ends_at = EXCLUDED.ends_at, created_at = now(),
    owner_on_aws = false, owner_notice_at = NULL, owner_notice_id = NULL;

-- Set or change the end time of existing pins. One statement for all snakes of
-- an owner, so that they get one email. Doesn't email twice.
UPDATE engine_proxy_pins SET ends_at = '2027-01-08 17:00+00'
WHERE battlesnake_id IN ('<battlesnake_id>', '<battlesnake_id>');
-- Clear it: the pin never ends, the banner goes away and the snake is back on the pin
UPDATE engine_proxy_pins SET ends_at = NULL, owner_on_aws = false WHERE battlesnake_id = '<battlesnake_id>';

-- Email the owner again (within 10 minutes, if the pin is ending)
UPDATE engine_proxy_pins SET owner_notice_at = NULL, owner_notice_id = NULL WHERE battlesnake_id = '<battlesnake_id>';

-- List pins
SELECT s.name, u.username, s.engine_region, p.backend, p.ends_at, p.ends_at <= now() AS ended,
       p.owner_on_aws,
       CASE WHEN p.owner_notice_at IS NULL THEN 'not yet'
            WHEN p.owner_notice_id IS NULL THEN 'no address'
            ELSE COALESCE(e.outcome, 'queued') END AS email,
       CASE WHEN e.outcome = 'sent' THEN e.finished_at END AS emailed_at,
       p.battlesnake_id
FROM engine_proxy_pins p
JOIN battlesnakes s ON s.battlesnake_id = p.battlesnake_id
JOIN users u ON u.user_id = s.user_id
LEFT JOIN notification_emails e ON e.notification_id = p.owner_notice_id
ORDER BY p.ends_at NULLS LAST, s.name;
```

- Pin all snakes of one owner in one transaction, so that they get one email.
- `owner_notice_at` is when Arena handled the email, not when it was sent. The
  listing shows whether it was. Outcomes such as `rate_limited` or `failed` are
  final, like for every other email, and so is "no address". Use the resend
  statement to try again.
- Changing or clearing the end time doesn't send a second email.

### If AWS dies

Running games keep calling it. Their moves fall back to the direct retry, and
failed info, start and end calls are only logged. The back-out SQL protects new
games. To force running games off AWS, unset the AWS URL and deploy: resumed
games then use Cloud Run. Their saved column still says AWS, so exclude that
window from comparisons.

### Comparing backends

```sql
-- Latency and timeouts per backend, last 24 hours
SELECT gb.engine_proxy_backend, count(*) AS moves,
       count(*) FILTER (WHERE st.timed_out) AS timeouts,
       count(*) FILTER (WHERE st.errored) AS errors,
       percentile_cont(0.5) WITHIN GROUP (ORDER BY st.latency_ms) FILTER (WHERE NOT st.timed_out) AS p50_ms,
       percentile_cont(0.95) WITHIN GROUP (ORDER BY st.latency_ms) FILTER (WHERE NOT st.timed_out) AS p95_ms
FROM game_battlesnakes gb JOIN snake_turns st USING (game_battlesnake_id)
WHERE gb.created_at > now() - interval '24 hours'
GROUP BY 1;
```

- Direct games show up as `direct`, and older ones as NULL.
- For a per-snake crossover comparison, also group by
  `COALESCE(gb.battlesnake_id, le.battlesnake_id)` with a
  `LEFT JOIN leaderboard_entries le ON le.leaderboard_entry_id = gb.leaderboard_entry_id`.
  Ladder rows have a NULL `gb.battlesnake_id`.
- `snake_turns` has no `created_at` index. Filter on
  `game_battlesnakes.created_at` and join on `game_battlesnake_id`, as above.
  Never scan `snake_turns` by time alone.
- `timed_out` is also true for network errors such as a 502, so it doesn't
  count proxy faults. Count those from the `proxy_fault_retry` logs, which
  carry `region` and `backend`.
- Redirected moves are logged as `snake_redirect_retry`, also with `region` and
  `backend`. They are not proxy faults.
- A move retried directly after a proxy fault stores the direct call's latency
  under the assigned backend.
- Judge a 48h comparison per snake and per hour. Exclude deploy, restart and
  back-out windows: a fresh proxy instance pays DNS and TLS before its first
  forward.
- `snake_turns` is pruned after `ARENA_TURN_RETENTION_DAYS` (default 30). Run
  comparisons before then.

### Adding a backend

1. Add a `ProxyBackend` variant, with its name and region.
2. Add its URL env var to `EngineProxyConfig` and `url_for`.
3. Add a migration that inserts its `engine_proxy_backends` row at weight 0.

## Deploy / canary notes (see also memory: projects/arena/docs/engine-regions.md)

- Target: the EC2 + Caddy module from infrastructure#51 (`aws/modules/engine-proxy`),
  **us-east-1 = Rust canary, eu-central-1 stays Go** as the 48h control.
  Flip the module's `image` var for us-east-1 to the new ECR repo (image push
  is out-of-band; CI does not push). No Cloud Run deploy is involved.
- **The restart window**: `ExecStartPre` (SSM fetch + ECR login + `docker pull`)
  plus `docker rm -f` before the new container listens leaves Caddy with no
  upstream for seconds — deploys/token rotations cost that window and must be
  marked/excluded from the 48h comparison.
- Arena-side switch: set `ENGINE_PROXY_AWS_US_EAST_1_URL` to the AWS endpoint,
  then move traffic with weights (see "Choosing a backend per snake"). Leave
  `ENGINE_PROXY_US_EAST4_URL` on Cloud Run. Arena sends one token to every
  proxy, so `ENGINE_PROXY_AUTH_TOKEN` must equal the proxy's
  `BATTLESNAKE_PROXY_AUTH_TOKEN` (compare by `sha256sum`, never by printing).
  **Do not add `RUST_LOG` to `/run/engine-proxy.env`** — it would override
  the baked filter (see above).
- Eyes envs (`EYES_ORG_ID`/`EYES_APP_ID`/`EYES_URL`) go in the module deploy
  notes and the canary checklist; at smoke time assert the boot log does
  **not** contain `Skipping Eyes layer` (a stale Eyes config went dark for
  weeks on arena once).
- 48h comparison: local-guard faults per 100k calls + proxy timeouts, judged
  **per snake and hourly** (one deadline-hugging snake can fake a regional
  regression), deploy/restart windows marked and excluded. Count by snakes
  via `snake_turns` ⋈ `game_battlesnakes`, not by distinct warn-log values.
  Watch the duel-frame proxy-fault signature (`StatusCode 0, Latency "0",
  Error ""` mid-game = proxy fault → fallback) and the community-triage
  equivalence ("moved out of bounds with 0ms latency" / "never received the
  /move request" = proxy-side, not the snake).
- Whether the 502/504 storm → instance-ejection loop seen on Cloud Run
  (DEV-1614) still applies on EC2 is unresolved — and mooted by the move; the
  per-request log line exists precisely to settle it if it recurs.

## Local checks

- `engine-proxy/scripts/load-check.sh` — symmetric Rust-vs-Go load check
  (50 mock snakes, half TLS behind a generated mini-CA + leaf, 200
  concurrency, 60s per phase): p50/p99 added latency, mock-side accept
  counts (new-connection share), RSS.
- `engine-proxy/scripts/drain-check.sh` — SIGTERM drain discrimination check.
- `engine-proxy/scripts/go-contract.sh` — local Go differential (builds the
  Go image from a local private checkout at the pinned commit; not CI — see
  above).
- Contract suite: `SQLX_OFFLINE=true cargo test -p arena --bin arena
  snake_client_contract_tests` (Rust in-process by default; Go with
  `ENGINE_PROXY_GO_TARGET=docker://<image>` — `--network host` is required so
  the container can reach the suite's loopback mock snakes; the harness
  labels + reaps its containers).

### Load-check results (local, 2026-10-26, Go 808c248 vs this PR)

Added latency = request wall time minus the mock's own delay, 200 concurrency,
60s per drive, run order Go → Rust → Rust-again. New-connection share is the
mock-side TCP-accept delta over requests (authoritative for both proxies).

| phase | proxy | p50 added | p99 added | new-conn share | RSS |
|---|---|---|---|---|---|
| http | Go | 1.6 ms | 3.8 ms | **34.5%** | 35.8 MiB |
| http | Rust | 1.5 ms | 2.7 ms | 10.1% | 34.0 MiB |
| http | Rust (warm) | 1.6 ms | 3.7 ms | 10.6% | — |
| https | Go | 1.9 ms | 3.9 ms | **37.2%** | 37.6 MiB |
| https | Rust | 1.6 ms | 3.3 ms | 11.4% | 34.7 MiB |
| https | Rust (warm) | 1.6 ms | 6.1 ms | 11.1% | — |

Zero failures across all six drives (~74k requests each). The Go column
reproduces DEV-1499 item 2 locally — ~35% of steady-state requests land on a
brand-new connection (`MaxIdleConnsPerHost: 2`), paying a full TCP+TLS
handshake on the critical path in the https phase; Rust's 8-idle-per-host pool
cuts that to ~11% (the residual is mock-side idle-timeout churn) with
equal-or-better p50/p99 and ~3 MiB less RSS.
