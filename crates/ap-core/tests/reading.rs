use ap_core::{DecodeError, Document, AS, AS_CONTEXT, PUBLIC};
use serde_json::{json, Value};

const AP: &str = "application/activity+json";
fn read(v: Value) -> Result<Document, DecodeError> {
    Document::decode(&serde_json::to_vec(&v).unwrap(), AP)
}

#[test]
fn aliases_are_scoped_and_public_is_not_a_suffix() {
    let doc=read(json!({
        "@context":[AS_CONTEXT,{"v": AS, "post":"v:Note", "recipients":{"@id":"v:to","@type":"@id"}}],
        "type":"post","v:items":[
            {"recipients":"v:Public"},
            {"@context":{"v":"https://example.org/ns#"},"to":"v:Public"},
            {"to":"v:Public"}
        ]
    })).unwrap();
    assert_eq!(doc.root().types().collect::<Vec<_>>(), ["Note"]);
    let items = doc.root().property("items").unwrap();
    assert_eq!(items[0]["to"], PUBLIC);
    assert_eq!(items[1]["to"], "https://example.org/ns#Public");
    assert_eq!(items[2]["to"], PUBLIC);
    assert!(!read(json!({"to":"v:Public"})).unwrap().root().is_public());
}

#[test]
fn public_spellings_and_expanded_identifiers_are_not_literals() {
    for audience in [
        json!(PUBLIC),
        json!("as:Public"),
        json!("Public"),
        json!({"@id":PUBLIC}),
    ] {
        assert!(read(json!({"cc":[audience]})).unwrap().root().is_public());
    }
    for private in [
        json!({"@value":PUBLIC}),
        json!("https://example.org/Public"),
        json!("as:public"),
        json!(" Public"),
    ] {
        assert!(!read(json!({"to":private})).unwrap().root().is_public());
    }
}

#[test]
fn rejects_duplicates_and_core_rebinding_but_not_long_extensions() {
    for s in [
        r#"{"to":"x","to":"y"}"#,
        r#"{"object":{"id":"x","\u0069d":"y"}}"#,
    ] {
        assert!(matches!(
            Document::decode(s.as_bytes(), AP),
            Err(DecodeError::DuplicateKey)
        ));
    }
    for ctx in [
        json!({"as":"https://wrong.example/"}),
        json!({"to":"as:bcc"}),
        json!({"@import":"https://example.net/"}),
    ] {
        assert!(matches!(
            read(json!({"@context":ctx})),
            Err(DecodeError::InvalidContext)
        ));
    }
    let entries: Vec<_> = (0..40)
        .map(|i| json!({format!("extra{i}"):format!("https://example.org/ns#{i}")}))
        .collect();
    let doc=read(json!({"@context":entries,"content":"a".repeat(1_000_000),"extra0":42,"other":{"raw":true}})).unwrap();
    assert_eq!(doc.original()["other"]["raw"], true);
    assert_eq!(
        doc.root().property("https://example.org/ns#0"),
        Some(&json!(42))
    );
}

#[test]
fn activitypub_media_types_do_not_enable_arbitrary_json() {
    let bytes = br#"{"type":"Note"}"#;
    let explicit = br#"{"@context":"https://www.w3.org/ns/activitystreams","type":"Note"}"#;
    for media in [
        AP,
        "application/ld+json; profile=\"https://www.w3.org/ns/activitystreams\"; charset=utf-8",
    ] {
        assert!(Document::decode(bytes, media).is_ok());
    }
    for media in ["application/json", "application/ld+json"] {
        assert!(matches!(
            Document::decode(bytes, media),
            Err(DecodeError::MediaType)
        ));
        assert!(Document::decode(explicit, media).is_ok());
    }
    for media in [
        "text/html",
        "application/ld+json; profile=\"https://example.org/ns\"",
    ] {
        assert!(matches!(
            Document::decode(explicit, media),
            Err(DecodeError::MediaType)
        ));
    }
}

#[test]
fn expanded_identifiers_are_distinct_from_literals_and_keywords() {
    let doc = read(json!({
        "@id":"https://example.org/a",
        "@type":[format!("{AS}Note"), "https://example.org/Question"],
        format!("{AS}to"):[{"@id":PUBLIC}],
        format!("{AS}content"):[{"@value":"안녕", "@language":"ko"}],
        "as:id":"not the identifier",
        "as:type":"not the type"
    }))
    .unwrap();
    assert_eq!(doc.root().id(), Some("https://example.org/a"));
    assert_eq!(
        doc.root().property(&format!("{AS}id")),
        Some(&json!("not the identifier"))
    );
    assert_eq!(
        doc.root().types().collect::<Vec<_>>(),
        ["Note", "https://example.org/Question"]
    );
    assert_eq!(doc.root().property("content"), Some(&json!("안녕")));
    assert!(doc.root().is_public());
    for value in [
        json!({"@context":{"dest":"as:to"},"dest":PUBLIC}),
        json!({format!("{AS}to"):PUBLIC}),
        json!({"@context":{"dest":{"@id":"as:to","@type":"@id"}},"dest":{"@value":PUBLIC}}),
    ] {
        assert!(!read(value).unwrap().root().is_public());
    }
    assert!(matches!(
        read(json!({"@id":"x","id":"x"})),
        Err(DecodeError::AmbiguousProperty)
    ));
    assert!(matches!(
        read(json!({"@context":{"to":{"@id":"as:to","@type":"@vocab"}}})),
        Err(DecodeError::InvalidContext)
    ));
}

#[test]
fn scoped_reset_keeps_each_list_entry_independent() {
    let mut page = json!({
        "@context":[AS_CONTEXT, {"outer":AS, "orderedItems":{
            "@id":format!("{AS}items"),"@type":"@id","@container":"@list","@context":null
        }}],
        "type":"OrderedCollectionPage","to":"outer:Public",
        "orderedItems":[
            {"@context":AS_CONTEXT,"type":"Note","to":"outer:Public"},
            {"@context":[AS_CONTEXT,{"local":AS}],"type":"Note","to":"local:Public"},
            {"@context":AS_CONTEXT,"type":"Note","to":"local:Public"}
        ]
    });
    let doc = read(page.clone()).unwrap();
    assert!(doc.root().is_public());
    let items = doc.root().property("orderedItems").unwrap();
    assert!(!ap_core::is_public(&items[0]));
    assert!(ap_core::is_public(&items[1]));
    assert!(!ap_core::is_public(&items[2]));
    page["orderedItems"] = json!([{"type":"Note","to":"Public"}]);
    assert!(matches!(
        read(page.clone()),
        Err(DecodeError::InvalidContext)
    ));
    page["@context"][1]["orderedItems"]["@context"] = json!({"to":"as:bcc"});
    assert!(matches!(read(page), Err(DecodeError::InvalidContext)));
}

#[test]
fn extension_contexts_do_not_change_the_standard_proof_vocabulary() {
    let doc = read(json!({
        "@context":[AS_CONTEXT, "https://unknown.example/instance-specific-vocab",
            "https://unknown.example/instance-specific-vocab",
            {"toot":"http://joinmastodon.org/ns#", "schema":"http://schema.org#",
             "featured":{"@id":"toot:featured","@type":"@id"},
             "focalPoint":{"@id":"toot:focalPoint","@container":"@list"},
             "value":"schema:value","Hashtag":"as:Hashtag",
             "Emoji":"toot:Emoji","sensitive":"as:sensitive",
             "manuallyApprovesFollowers":"as:manuallyApprovesFollowers"}],
        "type":"Person","id":"https://social.example/actor",
        "tag":{"type":"Emoji","name":":fox:"},
        "to":"as:Public","sensitive":false,"featured":"https://social.example/pinned"
    }))
    .unwrap();
    assert_eq!(
        doc.unresolved_contexts(),
        ["https://unknown.example/instance-specific-vocab"]
    );
    assert_eq!(
        doc.root().property("tag").unwrap()[0]["type"],
        "http://joinmastodon.org/ns#Emoji"
    );
    assert_eq!(
        doc.root()
            .property("http://joinmastodon.org/ns#featured")
            .unwrap(),
        "https://social.example/pinned"
    );
    assert!(doc.root().is_public());

    let doc = read(json!({"@context":"https://unknown.example/new","note":"retained"})).unwrap();
    assert_eq!(doc.unresolved_contexts(), ["https://unknown.example/new"]);
    assert!(!doc.root().is_public());
    assert_eq!(doc.original()["note"], "retained");
}

#[test]
fn collection_order_and_object_boundaries_survive_projection() {
    assert!(matches!(
        read(json!({"items":[],"orderedItems":[]})),
        Err(DecodeError::AmbiguousProperty)
    ));
    for list in [
        json!({"@list":[{"id":"x","content":"a"},{"id":"x","to":"Public"}]}),
        json!([{"id":"x","content":"a"},{"id":"x","to":"Public"}]),
    ] {
        let doc = read(json!({"orderedItems":list})).unwrap();
        let entries = doc
            .root()
            .property("orderedItems")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(entries.len(), 2);
        assert!(!ap_core::is_public(&entries[0]));
        assert_eq!(entries[1].get("content"), None);
    }
    let doc = read(json!({"items":{"id":"https://example.org/only"}})).unwrap();
    assert_eq!(
        doc.root().property("items").unwrap(),
        &json!(["https://example.org/only"])
    );
}

#[test]
fn referenced_terms_are_bounded_before_processing_even_when_later_redefined() {
    let mut chain = json!({});
    for n in 0..50 {
        chain[format!("t{n}")] =
            json!({"@id":"https://example.org/name","@type":format!("t{}",n+1)});
    }
    let context = json!([chain,{"t20":"as:Note"}]);
    assert!(matches!(
        read(json!({"@context":context})),
        Err(DecodeError::Limit)
    ));
    assert!(matches!(
        Document::decode(&vec![b' '; ap_core::MAX_DOCUMENT_BYTES + 1], AP),
        Err(DecodeError::Limit)
    ));
}
