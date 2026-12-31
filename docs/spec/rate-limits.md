# Rate limits

How many requests Arena accepts from one client, and what happens past the limit. Players and API users see this policy at `/rate-limits`. For how the limiter works and how to check it in production, see [Request rate limits](../rate-limits.md).

## Who gets counted

r[rate-limit.identity.anonymous]
Requests that aren't signed in MUST be counted per client IP address.

r[rate-limit.identity.account]
Requests from a signed-in player or an API token MUST be counted per account, whatever IP address they come from.

r[rate-limit.identity.multiplier]
An account MUST get five times each anonymous limit.

r[rate-limit.identity.invalid]
Requests with an invalid API token or a signed-out session MUST be counted per client IP address, like any other anonymous request.

r[rate-limit.identity.forwarded-for]
The client IP address MUST be the one our load balancer added to `X-Forwarded-For`. Addresses the client put there itself MUST be ignored.

r[rate-limit.identity.admin]
Admins MUST NOT be limited when signed in or using a personal API token. An app acting for an admin through OAuth MUST still be limited.

## Limits

The numbers here are for anonymous clients.

r[rate-limit.limit.replay]
A client MUST be limited to 60 game replay requests per minute. These are `/games/{id}/events` and `/games/{id}/frames`, with or without the `/api` prefix.

r[rate-limit.limit.replay-sockets]
A client MUST be limited to 20 replay WebSockets open at once. Closing one MUST free its place.

r[rate-limit.limit.leaderboard-entry]
A client MUST be limited to 20 requests per minute for leaderboard entry pages, `/leaderboards/{id}/entries/{entry_id}`.

r[rate-limit.limit.general]
A client MUST be limited to 120 requests per minute for everything else.

r[rate-limit.limit.independent]
The per-minute limits MUST be counted separately, so using up one leaves the others untouched.

r[rate-limit.limit.burst]
A client MUST be able to use a whole minute's requests at once. The allowance then refills steadily over the next minute.

r[rate-limit.limit.shared-hosts]
The site and the game engine host MUST share one count per client.

r[rate-limit.limit.exempt]
Health checks, static assets and `/.well-known/apple-app-site-association` MUST NOT be limited.

## Past the limit

r[rate-limit.refused.response]
A refused request MUST get `429 Too Many Requests`, a `Retry-After` header with the number of seconds to wait, and a link to the policy.

r[rate-limit.refused.free]
A refused request MUST NOT use up any of the client's allowance.

## Published policy

r[rate-limit.policy.page]
The policy MUST be public at `/rate-limits`, linked from the site footer, and show the limits Arena enforces.

r[rate-limit.conduct.contact]
Automated clients that aren't signed in MUST put a contact email or URL in their User-Agent.

r[rate-limit.conduct.no-evasion]
Clients MUST NOT rotate IP addresses or user agents to get around the limits.
