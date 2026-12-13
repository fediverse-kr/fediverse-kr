//! The approval and import ledgers live in public even during pre-migration checks.
diesel::table! {
    public.legacy_import_state (singleton) {
        singleton -> Bool,
        source_fingerprint -> Text,
        format_version -> Integer,
        state -> Text,
    }
}
diesel::table! {
    public.legacy_runtime_activation (singleton) {
        singleton -> Bool,
        format_version -> Integer,
        source_fingerprint -> Text,
        database_name -> Text,
        public_origin -> Text,
        asset_objects -> BigInt,
        asset_bytes -> BigInt,
    }
}
diesel::table! {
    public.legacy_asset_manifest (singleton) {
        singleton -> Bool,
        source_fingerprint -> Text,
        object_count -> BigInt,
        byte_count -> BigInt,
    }
}
diesel::table! {
    public.legacy_asset_files (object_key) {
        object_key -> Text,
        sha256 -> Text,
        byte_count -> BigInt,
    }
}
diesel::allow_tables_to_appear_in_same_query!(legacy_import_state, legacy_runtime_activation);
