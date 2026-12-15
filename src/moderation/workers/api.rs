use super::WorkerOverview;
#[cfg(feature = "server")]
use crate::{backend::config, membership::api::server::*};
#[cfg(feature = "server")]
use dioxus::fullstack::HeaderMap;
use dioxus::prelude::*;

#[get("/api/member/moderation/workers", headers: HeaderMap)]
pub async fn overview() -> Result<WorkerOverview, ServerFnError> {
    private_response();
    let state = config::state().await.map_err(|_| unavailable())?;
    let session = crate::moderation::api::session(state, &headers).await?;
    state
        .db
        .worker_overview(&session)
        .await
        .map_err(crate::moderation::api::failure)
}

#[get("/api/member/moderation/closures", headers: HeaderMap)]
pub async fn closures() -> Result<Vec<super::ClosureReview>, ServerFnError> {
    private_response();
    let state = config::state().await.map_err(|_| unavailable())?;
    let session = crate::moderation::api::session(state, &headers).await?;
    state
        .db
        .closure_review(&session)
        .await
        .map_err(crate::moderation::api::failure)
}

#[get("/api/member/moderation/peers", headers: HeaderMap)]
pub async fn peers() -> Result<super::PeerReview, ServerFnError> {
    private_response();
    let state = config::state().await.map_err(|_| unavailable())?;
    let session = crate::moderation::api::session(state, &headers).await?;
    crate::backend::crawler::peers::review(&state.db, &session, false)
        .await
        .map_err(crate::moderation::api::failure)
}

#[post("/api/member/moderation/peers/check", headers: HeaderMap)]
pub async fn check_peer() -> Result<super::PeerReview, ServerFnError> {
    private_response();
    let state = write_state(&headers).await?;
    let session = crate::moderation::api::session(state, &headers).await?;
    crate::backend::crawler::peers::review(&state.db, &session, true)
        .await
        .map_err(crate::moderation::api::failure)
}
