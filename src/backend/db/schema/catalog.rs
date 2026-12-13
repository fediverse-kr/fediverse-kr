diesel::table! {
    catalog_categories (id) {
        id -> Int8,
        name -> Text,
        label -> Text,
        emoji -> Nullable<Text>,
        display_order -> Int4,
        inserted_at -> Timestamp,
        updated_at -> Timestamp,
    }
}

diesel::table! {
    catalog_software (id) {
        id -> Int8,
        name -> Text,
        display_name -> Text,
        family -> Nullable<Text>,
        logo_key -> Nullable<Text>,
        description -> Nullable<Text>,
        tech_stack -> Nullable<Text>,
        features -> Nullable<Array<Text>>,
        website_url -> Nullable<Text>,
        category_tag -> Nullable<Text>,
        categories -> Nullable<Array<Text>>,
        brand_color -> Nullable<Text>,
        is_featured -> Bool,
        display_order -> Int4,
        inserted_at -> Timestamp,
        updated_at -> Timestamp,
    }
}

diesel::table! {
    catalog_software_state (software_id) {
        software_id -> Int8,
        revision -> Int8,
        locked -> Bool,
        header_key -> Nullable<Text>,
        logo_metadata -> Nullable<Jsonb>,
        header_metadata -> Nullable<Jsonb>,
        development_status -> Nullable<Text>,
    }
}

diesel::table! {
    catalog_software_edits (software_id, revision) {
        software_id -> Int8,
        revision -> Int8,
        actor_id -> Nullable<Uuid>,
        action -> Text,
        summary -> Text,
        snapshot -> Jsonb,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    catalog_category_state (category_id) {
        category_id -> Int8,
        revision -> Int8,
    }
}

diesel::table! {
    catalog_admin_events (id) {
        id -> Int8,
        software_id -> Nullable<Int8>,
        category_id -> Nullable<Int8>,
        revision -> Int8,
        actor_id -> Nullable<Uuid>,
        action -> Text,
        note -> Text,
        before_value -> Jsonb,
        after_value -> Jsonb,
        created_at -> Timestamptz,
    }
}

diesel::joinable!(catalog_software_state -> catalog_software (software_id));
diesel::allow_tables_to_appear_in_same_query!(catalog_categories, catalog_category_state);
