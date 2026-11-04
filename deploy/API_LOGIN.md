# API approval login (optional)

Mastodon-compatible OAuth (Mastodon, Akkoma, GoToSocial) and Misskey MiAuth are
alternative identity proofs. Approval alone
can create a membership, log in, reauthenticate, or attach an account to the
currently authenticated membership. They do not require a public post.
Public-post authentication remains the default. The three equal-width login tabs
are public-post federation authentication, local ID/password, and API login.
Mobile uses a native login-method select instead of tabs; the state is shared.
API login asks for the product and server address, not an account ID; the remote
approval screen selects the account.

## Enable deliberately

1. Deploy the embedded migration 202611040034_api_login.
2. Generate a random 32-byte key (for example: openssl rand -hex 32), store it in
   the deployment secret store as FEDKR_API_LOGIN_KEY, and back it up separately.
   Do not commit it, print it in logs, or replace it on every restart.
3. Set FEDKR_API_LOGIN_ENABLED=true. Without both this flag and a valid key,
   API provider buttons stay disabled with an explanatory message.
4. Use the correct, stable FEDKR_PUBLIC_ORIGIN. The Mastodon callback is
   <origin>/login/api/callback.
5. Leave FEDKR_API_LOGIN_ALLOW_REGISTRATION unset/false unless first-use
   Mastodon app creation is intended. Misskey MiAuth does not register an app.
   Existing stored Mastodon clients work with registration disabled.

The feature is not enabled by this change. No production credentials are bundled.
Registering a Mastodon client requires a visitor explicitly submitting the form
AND the registration flag. Startup, page views, crawlers, callback processing,
and automated tests never create remote apps.

## App registration and recovery

One client is reused per remote HTTPS origin + exact callback URL. A PostgreSQL
reservation is committed before calling POST /api/v1/apps. A global limit of
20 new reservations in 24 hours bounds accidental registrations. Concurrent
requests cannot create duplicate clients for the same origin/callback.

If the remote response is lost, the row remains pending or failed and further
attempts stop. There is intentionally no automatic retry or "delete and retry"
endpoint: the remote app may already exist. An operator must check the remote
server and reconcile/revoke that app before deliberately releasing the matching
reservation. Do not bulk-delete this registry. Moving to another public origin
creates another callback/client identity; plan that change explicitly.

Client secrets and temporary PKCE verifiers are encrypted with XChaCha20-Poly1305
and bound to their database records. Changing/losing FEDKR_API_LOGIN_KEY makes
stored credentials unreadable. Key rotation/recovery needs an explicit encrypted
record migration; restarting with a new key is not a rotation procedure.

## Trust and compatibility

- Mastodon: authorization code, state, PKCE S256, read:accounts only, then
  /api/v1/accounts/verify_credentials. The access token is never stored;
  remote revocation is attempted even if account validation fails.
- Misskey: fresh UUID MiAuth session, read:account, then
  /api/miauth/{session}/check. The returned token is not retained. MiAuth
  permission may still appear in the user's remote account settings; the user
  can revoke it there.
- WebFinger discovery remains required, but this path does not fetch an
  ActivityPub actor, outbox, or proof post. Thus signed actor fetching is not
  needed. After approval, the API username is resolved at the approved server
  through WebFinger, which must confirm an actor on that origin. Cross-domain
  WebFinger aliases whose API host will not resolve its own username are
  currently rejected rather than weakening identity checks.
- Unknown API forks, disabled OAuth/MiAuth, nonstandard WebFinger, and servers
  requiring signed WebFinger are not guaranteed to work. Do not silently fall
  back to an unrelated identity or invent an actor URL.
- Remote transport uses the existing HTTPS/DNS-pinned, private-address-blocking,
  no-redirect path, bounded bodies and timeouts.
- Each ten-minute attempt is bound to its browser cookie and exact local
  member/session (or logged-out state). Token exchange/check is claimed once.
  Account attachment and final consumption use the existing membership
  transaction, including conflict, legacy-member, ban, and reauthentication rules.
- Until remote approval, a server-first attempt has no known actor. Unlinking or
  withdrawing an identity therefore also cancels unbound attempts on that origin.
  This conservative rule can interrupt another pending login on the same server;
  it prevents an older, unbound approval from surviving identity removal.

## Restricted fetch notice

The public-post tab always explains that servers requiring authenticated fetching
are not yet supported by that login method and links to the auxiliary API tab.
Mastodon's official term is Authorized Fetch (also called secure mode), configured
with AUTHORIZED_FETCH. This is a compatibility limit of public-post verification,
not a claim that the service never signs HTTP requests.

Only explicit remote HTTP 401/403 errors add the contextual API-login suggestion.
They mean access was denied, not proof that Authorized Fetch is enabled. Timeouts,
404s, invalid handles and missing proof posts retain their own error handling.

Source: https://docs.joinmastodon.org/admin/config/#authorized_fetch

## Additional software

Official API documentation was reviewed on 2026-11-04; no remote apps were
registered and no GPL/AGPL implementation source was imported.

| Product | Implementation status | Boundaries |
| --- | --- | --- |
| GoToSocial | Added via shared Mastodon OAuth adapter | Same-origin NodeInfo must identify GoToSocial, with a parseable stable version >=0.19.0, before app registration. Older versions, prereleases and unverifiable versions are rejected. Split-domain WebFinger limits still apply. |
| Akkoma | Added via shared Mastodon OAuth adapter | Same-origin NodeInfo must identify Akkoma before app registration. Same read:accounts scope and identity checks; no expanded permissions. |
| Pixelfed | Mastodon-compatible client API and documented authorization-code flow | The docs list broad read, not read:accounts; validate least privilege, PKCE and canonical identity before reuse. Never silently widen scope. |
| Misskey derivatives | MiAuth adapter is a candidate only where that API is retained | Check each fork/version; ancestry alone is not compatibility evidence. |

Four buttons are now available: Mastodon, Misskey, Akkoma and GoToSocial. The latter
two store the Mastodon wire-protocol proof type, reuse the same per-origin client,
and have fake-remote integration coverage (new/repeat login, shared identity,
single registration, unchanged scope, and rejection before writes).
Live approval has NOT been exercised on any product. Deployment acceptance still
requires a consenting account and stable callback; a fake remote is not evidence
of a particular production version's compatibility.

Pixelfed remains deferred: its documented broad read scope exceeds read:accounts.
Do not retry app creation across providers as discovery, broaden permissions or
ask for remote passwords to paper over incompatibility.

Misskey also documents OAuth/IndieAuth from 2023.9.0, without app registration;
this is a future adapter option, not the currently implemented MiAuth flow.

Documentation:

- https://docs.gotosocial.org/en/latest/api/authentication/
- https://docs.akkoma.dev/stable/development/authentication_authorization/
- https://docs.akkoma.dev/stable/development/API/differences_in_mastoapi_responses/
- https://developers.pixelfed.org/api
- https://developers.pixelfed.org/api/authentication
- https://misskey-hub.net/en/docs/for-developers/api/token/oauth/

## Deployment checks

Keep callback HTML/API responses private/no-store and Referrer-Policy no-referrer.
The callback removes its query from browser history before verification. Configure
the reverse proxy and APM not to log the query for /login/api/callback: OAuth
codes/state can arrive in its URL before application JavaScript runs.

For first live acceptance, use one consenting test account per product and a
single stable callback. Verify login, repeat login (same membership/client),
linking, rejection of another account, and server-side revocation/settings.
Do not run exploratory app registration across a server list.

Automated integration tests use only an empty, isolated loopback PostgreSQL
database and an in-process fake remote API. They do not prove live compatibility:

    FEDKR_TEST_DATABASE_URL=postgresql://fedkr_dev@127.0.0.1:16439/fedkr_test \
      cargo test --locked --no-default-features --features server \
      --bin fediversekr2 api_login -- --include-ignored --test-threads=1

Schema rollback refuses to discard registered remote-app records or active
API-linked identities. Disable the feature flag first for a reversible rollout
pause; do not erase member identity data to force a down migration.

## Local verification (2026-11-04)

- Latest full server unit suite: 201 passed; 153 database/explicit-fixture cases
  skipped by that run. A separate server-first membership/API/public-post run
  passed all 32 selected tests against disposable PostgreSQL 14. An earlier
  31-test run also included operator verification eligibility.
- Desktop 1440px and mobile 390px: hydrated form controls, no horizontal overflow,
  callback query removal, private/no-store and no-referrer headers verified in Edge.
  Invalid local input/callbacks fail safely. No live provider approval was tested.
- Latest responsive review at 1440/390/320px: equal desktop tabs and native mobile
  select share selection and panel state, including after resize. Their selected
  background/underline styling matches. All four product controls and the
  permanent API link passed without horizontal overflow or browser page errors.
  Earlier mocked access-denial coverage confirms server-address preservation and
  no contextual shortcut for ordinary network errors.
- The nine newly introduced crates declare MIT OR Apache-2.0 licensing.
  semver 1.0.28 was already locked transitively and is now used directly for the
  server version gate; its declaration is also MIT OR Apache-2.0.
  Full cargo-about notice generation requires filling the pre-existing
  cross-platform cache: the offline run stopped at the missing
  rustls-platform-verifier-android 0.2.0 crate, before license generation.
- Remote app registrations: zero. Development preview explicitly disables them.
- Korean UI copy review preserved the existing member-continuity message and
  changed only its now-outdated public-post requirement; change-rate check 11.1%.
