# Request rate limits

Arena enforces the public policy at `/rate-limits` (footer: "API & Rate Limits"). The code is in
`server/src/rate_limit.rs`, and the page renders from the same `POLICY` constant, so the page and
the enforcement can't drift apart. It was added in DEV-2972 after the `bsdump/1.0` scraper pinned
the single 1-vCPU instance on 2026-12-07/08.

## Policy

| | Anonymous (per IP) | Signed in / API token (per account) |
|---|---|---|
| Replay routes, per minute | 60 | 300 |
| Concurrent replay WebSockets | 20 | 100 |
| Leaderboard entry pages, per minute | 20 | 100 |
| Everything else, per minute | 120 | 600 |

- Replay routes: `/games/{id}/events` (the replay WebSocket) and `/games/{id}/frames`, both with
  and without the `/api` prefix and on the engine host.
- Leaderboard entry pages: the site page `/leaderboards/{id}/entries/{entry_id}` (~1.4s each).
- History: replays started at 20/min (100 per account) and 10 sockets (50 per account). They
  were raised on 2026-12-09 after DEV-3002 moved finished-game replays to the GCS archive. A prod
  load test that day ran 300/min clean and 600/min at ≲25% CPU, i.e. ≲25ms CPU per replay
  (numbers on DEV-2972). Leaderboard entry pages stayed at 20/min.
- Exempt routes: `/health`, `/healthz/*`, `/assets/*`, `/brand/*`, `/favicon.ico`, `/robots.txt`, `/.well-known/apple-app-site-association`.
- Exempt accounts: admins (`users.is_admin`) signed in or on a personal API token are not limited,
  so the operators can load-test and bulk-export. A token an admin granted to an OAuth client is
  still limited. Admin status is cached with the identity for up to 60s.
- Each limit is a token bucket: a client can burst up to the per-minute number, and the bucket
  refills steadily over the minute. A refused request spends no token.
- A client over a limit gets `429` with `Retry-After` in seconds. The replay-socket cap answers
  `Retry-After: 10`.
- The page also states two rules that nothing in code enforces: no IP or user-agent rotation to
  dodge limits, and unsigned automated clients must put a contact in their User-Agent. The Terms
  page carries both rules too.

## How it works

- One middleware, `rate_limit::enforce`, is layered on all three host routers: site, engine and
  play. Routes are classified by path, not `MatchedPath`, so the classification is the same
  across hosts and the `/api` nest.
- Identity:
  - A bearer token is resolved through `authenticate_token`.
  - Otherwise the private session cookie is resolved through `get_session_with_user`.
  - Lookups are cached in memory for 60s.
  - Invalid credentials, anonymous sessions and lookup errors all fall back to the client IP.
- Client IP: the `X-Forwarded-For` entry just before the trailing
  `RATE_LIMIT_TRUSTED_PROXY_HOPS` entries (default 1). Google's LB appends
  `<client>, <LB ip 136.110.251.85>`, and anything further left is client-supplied. This was
  verified on prod spans 2026-12-08. If you add a proxy hop in front of the LB, bump the env var.
- A request with no account and no XFF is not limited. That covers local dev, tests and internal
  callers.
- The replay socket holds a `ReplaySlot` (an `Arc` guard) that `game_events_websocket` moves into
  the upgrade task, so the slot frees when the socket ends.
- Counters live in process memory. That is only correct with one instance (min = max = 1). With N
  instances, every limit would effectively be N times higher.
- Kill switch: `RATE_LIMITS_ENABLED=false`.

## Checking it in prod

Use the PostHog traces recipe in the memory repo's `projects/arena/docs/traffic-spike-triage.md`.
Break down `http.response.status_code` per `user_agent.original`, using raw span samples, and look
for 429s on the offending UA.
