# fedkr-federation

An MIT OR Apache-2.0, non-published Rust crate providing the bounded
ActivityPub account-resolution and public-post verification foundation used
by Fediverse.kr. Its default feature set is read-only. It has no Dioxus,
Diesel, member database, or environment-variable dependency; callers inject a
`FederationTransport` or construct the supplied HTTP transport with an
application-owned signer.

## Reading and discovery

Use `FederationClient` for account lookup and verification. The ordinary
JSON methods on `FederationTransport` are for WebFinger and native API calls.
For ActivityPub implement `get_ap_document` and return the request URL,
Content-Type and original bytes in `RawDocument`, respecting the passed
body limit. This preserves duplicate keys until the offline
[ap-core reader](../ap-core/README.md) can reject them. The client bounds
requests, never downloads JSON-LD contexts and never treats metadata as proof.

Verification inspects up to 10 recent outbox activities by default, not
10 matching Notes. Use `FederationClient::with_recent_item_limit(NonZeroU8)`
to set a different window for both the outbox and native candidate lookup.
Only Create and Note references are followed for each item. Page, time and
byte budgets still apply. An incomplete search is not a successful miss.

The separate `nodeinfo` module selects a 2.1 or 2.0 discovery link and reads
metadata without making network requests. Use `LinkPolicy::SameOrigin` for
login checks and `LinkPolicy::Public` for directory crawling. DNS and redirect
checks remain the responsibility of the HTTP transport.

## Optional live read check

From the workspace root, name one public account that permits automated
reads. This example uses the Fedify project's public account:

```sh
FEDKR_PUBLIC_ACCOUNT=fedify@hollo.social cargo test --locked -p fedkr-federation --lib public_read_smoke -- --ignored --nocapture
```

By default the test makes at most six unsigned HTTPS GETs in 45 seconds: optional
same-origin NodeInfo discovery and metadata, WebFinger, the actor, the
outbox and its first page. No keys, database, login, posts or remote
context fetches are involved. HTTP and cross-origin page links are refused,
not upgraded or redirected. A missing NodeInfo link is nonfatal. A 401
means that this unsigned request was denied, not that a signed login would
fail. The last successful step identifies where processing stopped.
`PageCycle` means that a page link pointed to a previously requested URL.
The link was not fetched again; this is not evidence of an empty outbox.
`page=ok` counts entries, links and embedded Notes attributed to this account.
Zero embedded Notes does not mean there are no posts: some outboxes contain
only links. To inspect one item, prefix the command with `FEDKR_PUBLIC_ITEM=1`
(1-based, up to 30). This permits up to two more same-origin GETs, for the
activity and its object. It never follows an Announce to its target. The
diagnostic reports field presence and addressing, not content or identity
proof.
The test is ignored unless explicitly selected; do not run it in CI.

## Optional publishing capability

Enable `publish` to prepare an immutable public ActivityStreams `Create` with
a `Note` that has its own ActivityStreams context, then explicitly make one signed HTTP POST through
`delivery::HttpActivitySender` (or an implementation of `ActivitySender`).
The caller supplies the stable activity/object IDs, actor and followers URLs,
text, and published timestamp. Stable IDs let a host recognize its own
retries; this crate does not deduplicate sends or promise delivery exactly
once. `HttpActivitySender` performs one bounded attempt to one supplied inbox;
it does not discover recipients, fan out to followers, persist an outbox, or
schedule retries. Its `Accepted` result means the remote HTTP endpoint
returned a 2xx response, not that the post was stored, delivered onward, or
displayed to users.

This crate does not host actors, serve WebFinger/actor/outbox/object resources,
or process inbound inbox activities. Those server-side capabilities remain
unimplemented. The application's legacy `/actor/inbox` compatibility route
is a bounded no-op response and is not an inbound ActivityPub implementation.

`social_post` and `status_bot` are synthetic dry-runs: they prepare an
activity and print JSON to stdout; neither contacts an instance nor uses
real account data. Example:

```sh
cargo run -p fedkr-federation --features publish --example social_post
```

Test the read-only default and the opt-in publishing surface with:

```sh
cargo test --locked --offline -p ap-core -p fedkr-federation
cargo test --locked --offline -p fedkr-federation --features publish
```

## Signing compatibility

The HTTP signer uses `rsa` 0.10.0 for RSA-SHA256 PKCS#1 v1.5 signatures.
Existing PKCS#1 and PKCS#8 private keys remain valid. Tests cover signed GET
queries and, with `publish`, the destination, content type and exact POST body.
See the [dependency policy](../../docs/dependency-policy.md) for verification.
