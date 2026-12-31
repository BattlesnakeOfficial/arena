# OAuth

How another app gets permission to act for a player on the Arena API, and what it can do with that permission. For parameters, error codes and worked examples, see [OAuth: acting for a player](../oauth.md). The official Battlesnake app has no secret and follows a few rules of its own, which are described there and not here.

## Registering an app

r[oauth.app.admin-only]
An app MUST be registered by an Arena admin.

r[oauth.app.redirect-uris]
A registered redirect address MUST use `https`. For local development it can also use `http` on `localhost` or another loopback address. It MUST NOT contain a `#` fragment.

## Asking for access

r[oauth.request.redirect]
Arena MUST only send players to a redirect address that exactly matches one the app registered. If it doesn't match, or the app is unknown or disabled, the player MUST see an error page instead.

r[oauth.request.errors]
Any other problem with the request MUST send the player back to the app with an `error` and the app's own `state` value.

r[oauth.request.pkce]
A request without a PKCE challenge using `S256` MUST be refused.

r[oauth.request.scopes]
If a request includes any permission the app isn't allowed to ask for, the whole request MUST be refused. No app can ask for `tokens.manage` or `admin`.

r[oauth.request.login]
A player who isn't signed in MUST be sent to sign in and then returned to the same request.

## The approval screen

r[oauth.approval.screen]
The approval screen MUST show the app's name and every permission it asked for, and let the player choose between all of their snakes and only the ones they pick.

r[oauth.approval.explicit]
An app MUST NOT get access unless the player approves the request on the screen Arena showed them.

r[oauth.approval.deny]
If the player denies the request, they MUST be sent back to the app with `access_denied`.

r[oauth.approval.email]
The player MUST be able to approve the request but keep their email address private. Every other permission is granted as requested.

## Getting a token

r[oauth.code.lifetime]
The code an app gets after approval MUST expire after 10 minutes.

r[oauth.code.binding]
A code MUST only work for the app it was issued to, with the same redirect address and the matching PKCE verifier.

r[oauth.code.replay]
If an app uses a code a second time, the request MUST fail and the token it got the first time MUST be revoked.

r[oauth.code.superseded]
Unused codes MUST stop working when the player approves the app again, changes its snakes, or revokes its access.

r[oauth.token.credentials]
An app MUST authenticate with its client ID and secret to exchange a code. It can send them in the form body or with HTTP Basic, but not both.

r[oauth.token.no-expiry]
A token MUST NOT expire on its own.

## What a token can do

r[oauth.access.permissions]
A token MUST only allow what the player granted. A request that needs a permission the token lacks MUST get `403 Forbidden`, and snake URLs it can't see MUST be left out of responses.

r[oauth.access.selected]
If the player picked specific snakes, permissions for individual snakes MUST only work on those and on snakes the app creates with that token.

r[oauth.access.account-wide]
Picking specific snakes MUST NOT limit listing the player's snakes or starting games. Those permissions cover all of the player's snakes.

r[oauth.access.delete]
An app MUST only be able to delete snakes it created.

## Changing or ending access

r[oauth.revoke.player]
When a player revokes an app, its token MUST stop working immediately.

r[oauth.revoke.selection]
When a player changes which snakes an app can use, the change MUST apply to the app's next request, with the same token.

r[oauth.revoke.replaced]
An app MUST have at most one working token per player. After a new approval, the old token MUST keep working until the app exchanges the new code.

r[oauth.revoke.disabled]
Disabling an app MUST stop all of its tokens. They work again if the app is re-enabled.

## Hosting providers

A hosting provider is an app that runs snake servers for players. An admin registers it along with the domains it hosts on.

r[oauth.hosting.mark]
Only hosting providers can mark a snake as hosted. The provider MUST have the player's permission to change the snake's URL, and the URL MUST be on one of the provider's domains or a subdomain of one.

r[oauth.hosting.conflict]
A provider MUST NOT be able to mark a snake that another provider already hosts.

r[oauth.hosting.cleared]
When a snake's URL moves off its provider's domains, the hosting mark MUST be removed.

## What apps have to do themselves

r[oauth.conduct.secret]
An app MUST keep its client secret on its own servers.

r[oauth.conduct.state]
An app that sends a `state` value MUST check that the same value comes back.

r[oauth.conduct.player-id]
An app MUST identify players by the `id` from `/api/me`, not by username.
