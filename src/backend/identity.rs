//! First authentication and later linking use fresh public ActivityPub posts.
//! Database challenge consumption and session issuance belong to member service.
pub use super::federation::{FederationClient, ResolvedActor, VerifiedIdentity};

const RECENT_PROOF_ITEMS: std::num::NonZeroU8 = std::num::NonZeroU8::new(10).unwrap();

pub fn client_with_signer(
    signer: std::sync::Arc<dyn super::federation::http_signature::RequestSigner>,
) -> FederationClient<super::federation::transport::HttpTransport> {
    FederationClient::new_shared(super::federation::transport::HttpTransport::new(signer))
        .with_recent_item_limit(RECENT_PROOF_ITEMS)
}
