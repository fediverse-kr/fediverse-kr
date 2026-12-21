# ap-core

An offline Rust reader for the ActivityStreams subset used by Fediverse.kr.
MIT OR Apache-2.0. Not published. No network loader, runtime, database, account
verification policy or web framework.

Read each fetched URL as a new document. An inner Note may inherit the
Create's inline prefixes, but another response must define its own prefixes.
A public audience on an activity is not proof of a public Note.

```rust
fn main() -> Result<(), ap_core::DecodeError> {
    let raw = br#"{
        "@context": "https://www.w3.org/ns/activitystreams",
        "type": "Create",
        "object": {"type": "Note", "to": "as:Public"}
    }"#;
    let doc = ap_core::Document::decode(raw, "application/activity+json")?;
    assert!(doc.unresolved_contexts().is_empty());
    let note = doc.root().object().unwrap();
    assert!(note.is_public());
    assert!(!doc.root().is_public());
    Ok(())
}
```

Use `original()` to inspect unprojected JSON. The caller retains the original
bytes for any signature checks. `root()` returns a view, not a trusted identity.
`property()` and `into_fields()` are currently JSON-backed. Unresolved remote
contexts are reported, never fetched or used to supply identity or
recipient aliases. They do not invalidate standard ActivityStreams fields.
For identity checks validate the origin, author, object ID,
freshness and contents independently. Do not use a general JSON parse as a
fallback when this reader rejects a document.

The built-in vocabulary covers the reader's AS2 fields, not every W3C term.
Oxigraph's JSON-LD processor resolves the inline vocabulary locally; the
reader preserves embedded object boundaries and collection order. It does
not merge graphs, verify signatures, expand relative URLs, or support all
JSON-LD 1.1 contexts. A scoped null context on standard `items` or
`orderedItems` clears inherited aliases. Each embedded activity in that list
needs its own AS2 context. This does not allow arbitrary context resets.

The input limit is 8 MiB per document. Use `application/activity+json` or the
ActivityStreams profile of `application/ld+json`. Unprofiled JSON-LD and
ordinary JSON require an explicit AS2 context. Duplicate keys, ambiguous
properties and conflicting core terms are errors. See the
[support matrix and limits](../../docs/activitypub-reading.md).

Run from the workspace root:

```sh
cargo test --locked -p ap-core
```
