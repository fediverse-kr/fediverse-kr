//! Persistence schema only. Domain and HTTP modules do not import this module.
mod catalog;
pub(super) mod legacy;
pub(super) use catalog::*;

diesel::table! {
    hosting_services (slug) {
        slug -> Text, name -> Text, website_url -> Text, scope -> Text, software -> Text,
        provider_responsibilities -> Text, customer_responsibilities -> Text,
        source_url -> Text, checked_on -> Nullable<Date>, revision -> Int8,
        updated_at -> Timestamptz,
        operator_region -> Text, korean_support -> Nullable<Bool>, classification_source_url -> Text,
    }
}
diesel::table! {
    hosting_service_edits (slug, revision) {
        slug -> Text, revision -> Int8, actor_id -> Nullable<Uuid>, action -> Text,
        summary -> Text, snapshot -> Jsonb, created_at -> Timestamptz,
    }
}
diesel::table! {
    member_legacy_claims (member_id) {
        member_id -> Uuid,
        handle -> Text,
        actor_url -> Nullable<Text>,
        claimed_at -> Nullable<Timestamptz>,
    }
}
diesel::table! {
    member_users (id) {
        id -> Uuid,
        login_id -> Nullable<Text>,
        display_name -> Text,
        password_hash -> Nullable<Text>,
        is_banned -> Bool,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
    }
}
diesel::table! {
    member_sessions (id) {
        id -> Uuid,
        member_id -> Uuid,
        token_hash -> Bytea,
        created_at -> Timestamptz,
        expires_at -> Timestamptz,
        authenticated_at -> Timestamptz,
        federated_authenticated_at -> Nullable<Timestamptz>,
    }
}
diesel::table! {
    member_linked_accounts (id) {
        id -> Uuid,
        member_id -> Uuid,
        actor_url -> Text,
        handle -> Text,
        display_name -> Text,
        profile_url -> Text,
        provider -> Text,
        provider_origin -> Text,
        provider_subject_id -> Text,
        is_public -> Bool,
        verified_at -> Timestamptz,
        account_created_at -> Nullable<Timestamptz>,
        account_created_at_verified_at -> Nullable<Timestamptz>,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
    }
}
diesel::table! {
    member_link_challenges (id) {
        id -> Uuid,
        purpose -> Text,
        member_id -> Nullable<Uuid>,
        session_id -> Nullable<Uuid>,
        browser_binding_hash -> Bytea,
        code_hash -> Bytea,
        actor_url -> Text,
        handle -> Text,
        display_name -> Text,
        profile_url -> Text,
        outbox_url -> Text,
        actor_published_at -> Nullable<Timestamptz>,
        created_at -> Timestamptz,
        expires_at -> Timestamptz,
        consumed_at -> Nullable<Timestamptz>,
        verified_post_url -> Nullable<Text>,
    }
}
diesel::table! {
    member_auth_rate_limits (scope, key_hash) {
        scope -> Text,
        key_hash -> Bytea,
        attempts -> Int4,
        resets_at -> Timestamptz,
    }
}
diesel::table! {
    federation_instance_keys (singleton) {
        singleton -> Bool,
        private_key_pem -> Text,
        created_at -> Timestamptz,
    }
}
diesel::joinable!(member_sessions -> member_users (member_id));
diesel::table! {
    directory_sites (id) {
        id -> Uuid,
        icon_collection_version -> SmallInt, next_image_check_at -> Timestamptz, next_description_check_at -> Timestamptz, health_gap_at -> Nullable<Timestamptz>,
        domain -> Text, name -> Nullable<Text>, description -> Nullable<Text>,
        is_hidden -> Bool, is_force_hidden -> Bool, is_closed -> Bool,
        created_at -> Timestamptz, updated_at -> Timestamptz,
    }
}
diesel::table! {
    directory_observations (site_id) {
        site_id -> Uuid, is_alive -> Bool, response_time_ms -> Nullable<Int4>,
        status_code -> Nullable<Int4>, health_error -> Nullable<Text>, checked_at -> Timestamptz,
        software -> Nullable<Text>, software_version -> Nullable<Text>, observed_name -> Nullable<Text>,
        observed_description -> Nullable<Text>, registration_open -> Nullable<Bool>,
        user_count -> Nullable<Int8>, active_user_count -> Nullable<Int8>, status_count -> Nullable<Int8>,
        nodeinfo_checked_at -> Nullable<Timestamptz>, nodeinfo_error -> Nullable<Text>, avg_response_time_7d -> Nullable<Int4>,
        outage_started_at -> Nullable<Timestamptz>,
    }
}
diesel::table! {
    directory_jobs (id) {
        id -> Uuid, site_id -> Uuid, scheduled_at -> Timestamptz, state -> Text,
        attempts -> Int4, lease_token -> Nullable<Uuid>, lease_until -> Nullable<Timestamptz>,
        owner_requested -> Bool,
        last_error -> Nullable<Text>, completed_at -> Nullable<Timestamptz>,
    }
}
diesel::table! {
    directory_health_checks (job_id) {
        job_id -> Uuid, site_id -> Uuid, is_alive -> Bool, response_time_ms -> Nullable<Int4>,
        status_code -> Nullable<Int4>, error -> Nullable<Text>, checked_at -> Timestamptz,
    }
}
diesel::table! {
    directory_icons (site_id) {
        site_id -> Uuid, mime -> Text, bytes -> Bytea, fetched_at -> Timestamptz,
        collection_version -> Int2,
    }
}
diesel::joinable!(directory_icons -> directory_sites (site_id));
diesel::table! {
    directory_headers (site_id) {
        site_id -> Uuid, mime -> Text, bytes -> Bytea, fetched_at -> Timestamptz,
    }
}
diesel::joinable!(directory_headers -> directory_sites (site_id));
diesel::table! {
    directory_site_registrations (site_id) {
        site_id -> Uuid, member_id -> Nullable<Uuid>, created_at -> Timestamptz,
    }
}
diesel::table! {
    directory_alert_events (id) {
        id -> Uuid, site_id -> Nullable<Uuid>, software_id -> Nullable<Int8>,
        event_type -> Text, event_key -> Text,
        created_at -> Timestamptz, public_materialized_at -> Nullable<Timestamptz>,
        outage_started_at -> Nullable<Timestamptz>, recovered_at -> Nullable<Timestamptz>,
    }
}
diesel::table! {
    directory_alert_outbox (id) {
        id -> Uuid, event_id -> Uuid, channel -> Text,
        state -> Text, attempts -> Int4, available_at -> Timestamptz,
        lease_token -> Nullable<Uuid>, lease_until -> Nullable<Timestamptz>,
        last_error -> Nullable<Text>, sent_at -> Nullable<Timestamptz>,
        created_at -> Timestamptz, updated_at -> Timestamptz,
    }
}
diesel::table! {
    maintenance_schedule (name) {
        name -> Text, last_slot -> Int8,
    }
}
diesel::table! {
    directory_owner_challenges (id) {
        id -> Uuid, member_id -> Uuid, session_id -> Uuid, domain -> Text,
        code_hash -> Bytea, created_at -> Timestamptz, expires_at -> Timestamptz,
    }
}
diesel::table! {
    directory_site_details (site_id) {
        site_id -> Uuid, owner_id -> Nullable<Uuid>, owner_method -> Nullable<Text>,
        rules -> Nullable<Text>, language -> Nullable<Text>, tags -> Nullable<Array<Text>>,
        invite_only -> Nullable<Bool>, approval_required -> Nullable<Bool>, owner_comment -> Nullable<Text>,
        revision -> Int8, updated_at -> Timestamptz,
        refresh_requested_at -> Nullable<Timestamptz>, refresh_job_id -> Nullable<Uuid>,
    }
}
diesel::table! {
    stored_files (object_key) {
        object_key -> Text, sha256 -> Text, byte_count -> Int8,
    }
}
// Only the legacy site fields needed by the runtime and its fixtures.
diesel::table! {
    legacy_sites (id) {
        id -> Uuid, domain -> Text, is_force_hidden -> Bool, favicon_key -> Nullable<Text>,
        admin_user_id -> Nullable<Uuid>, admin_verified_via -> Nullable<Text>,
        inserted_at -> Timestamp, updated_at -> Timestamp,
    }
}
diesel::table! {
    member_admin_roles (member_id) {
        member_id -> Uuid,
        granted_at -> Timestamptz,
    }
}

diesel::table! {
    member_profile_media (member_id) {
        member_id -> Uuid,
        source_account_id -> Nullable<Uuid>,
        avatar_key -> Nullable<Text>,
        emojis -> Jsonb,
        revision -> Int8,
        request_id -> Nullable<Uuid>,
        requested_at -> Nullable<Timestamptz>,
        refreshed_at -> Nullable<Timestamptz>,
        refresh_failed -> Bool,
    }
}

diesel::table! {
    profile_refresh_jobs (batch_id, member_id) {
        batch_id -> Uuid,
        member_id -> Uuid,
        state -> Text,
        attempts -> Int4,
        lease_token -> Nullable<Uuid>,
        lease_until -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    profile_refresh_batches (id) {
        id -> Uuid,
        actor_id -> Nullable<Uuid>,
        state -> Text,
        created_at -> Timestamptz,
        finished_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    legacy_members (id) {
        id -> Uuid,
        fediverse_handle -> Text,
        fediverse_domain -> Text,
        display_name -> Nullable<Text>,
        avatar_url -> Nullable<Text>,
        avatar_key -> Nullable<Text>,
        emojis -> Nullable<Jsonb>,
        verified_at -> Nullable<Timestamp>,
        account_created_at -> Nullable<Timestamp>,
        last_login_at -> Nullable<Timestamp>,
        is_banned -> Nullable<Bool>,
        inserted_at -> Timestamp,
        updated_at -> Timestamp,
    }
}

diesel::table! {
    media_deletions (sha256) {
        sha256 -> Text,
        byte_count -> Int8,
        attempts -> Int4,
        available_at -> Timestamptz,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    directory_site_edits (id) {
        id -> Uuid,
        site_id -> Uuid,
        actor_id -> Nullable<Uuid>,
        action -> Text,
        revision -> Int8,
        previous -> Jsonb,
        created_at -> Timestamptz,
        admin_note -> Nullable<Text>,
        admin_change -> Nullable<Jsonb>,
    }
}

diesel::table! {
    moderation_events (id) {
        id -> Uuid,
        actor_id -> Nullable<Uuid>,
        target_kind -> Text,
        target_id -> Uuid,
        report_id -> Nullable<Uuid>,
        action -> Text,
        before_state -> Text,
        after_state -> Text,
        note -> Text,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    community_reports (id) {
        id -> Uuid,
        reporter_id -> Nullable<Uuid>,
        comment_id -> Nullable<Uuid>,
        resolved_by_id -> Nullable<Uuid>,
        reason -> Text,
        detail -> Nullable<Text>,
        status -> Text,
        admin_note -> Nullable<Text>,
        resolved_at -> Nullable<Timestamp>,
        inserted_at -> Timestamp,
        updated_at -> Timestamp,
    }
}

diesel::table! {
    community_comments (id) {
        id -> Uuid,
        user_id -> Nullable<Uuid>,
        server_id -> Uuid,
        parent_id -> Nullable<Uuid>,
        body -> Text,
        is_deleted -> Nullable<Bool>,
        inserted_at -> Timestamp,
        updated_at -> Timestamp,
    }
}

diesel::table! {
    community_report_evidence (report_id) {
        report_id -> Uuid,
        body -> Text,
        author_name -> Text,
        comment_updated_at -> Timestamp,
    }
}

diesel::table! {
    legacy_health_checks (id) {
        id -> Uuid,
        server_id -> Uuid,
        is_alive -> Bool,
        response_time_ms -> Nullable<Int4>,
        status_code -> Nullable<Int4>,
        error -> Nullable<Text>,
        checked_at -> Timestamp,
    }
}
diesel::allow_tables_to_appear_in_same_query!(
    member_admin_roles,
    member_profile_media,
    profile_refresh_jobs,
    profile_refresh_batches,
    legacy_members,
    member_legacy_claims,
    media_deletions,
    directory_site_edits,
    moderation_events,
    community_reports,
    community_comments,
    community_report_evidence,
    catalog_software,
    catalog_software_state,
    legacy_sites,
    stored_files,
    directory_sites,
    directory_observations,
    directory_jobs,
    directory_health_checks,
    directory_icons,
    directory_headers,
    directory_alert_events,
    directory_alert_outbox,
    directory_site_details,
    member_users,
    member_sessions,
    member_linked_accounts,
    member_link_challenges,
    member_auth_rate_limits
);
diesel::allow_columns_to_appear_in_same_group_by_clause!(
    profile_refresh_batches::state,
    profile_refresh_jobs::state
);
