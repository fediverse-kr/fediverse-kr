//! Per-operation ActivityPub transport budget. Decoding, collection traversal
//! and service-specific checks (including same-origin) live in the caller.
use super::{
    activitypub::MAX_PAGES,
    proof_fallback::MAX_AP_CANDIDATES,
    transport::{safe_url, FederationTransport, RawDocument, MAX_AP_BODY_BYTES},
    FederationError,
};
use std::{collections::HashMap, num::NonZeroU8, sync::Arc};
use url::Url;

pub(crate) const MAX_AP_TOTAL_BYTES: usize = 32 * 1024 * 1024;
pub(crate) struct FetchBudget {
    remaining: usize,
    recent_item_limit: NonZeroU8,
    max_requests: usize,
    // At most max_requests entries and MAX_AP_TOTAL_BYTES of raw response
    // bytes. Reuse a fetched representation, not a new snapshot of the URL.
    documents: HashMap<Url, Result<Arc<RawDocument>, FederationError>>,
    terminal: Option<FederationError>,
}
impl FetchBudget {
    pub(crate) fn new(recent_item_limit: NonZeroU8) -> Self {
        let items = usize::from(recent_item_limit.get());
        // Actor, outbox/pages, up to two references per item (Create + Note),
        // and canonical native-discovery candidates. N is at most 255, so
        // the cache's maximum entry count is bounded even for custom N.
        let max_requests = 1 + MAX_PAGES + 2 * items + items.min(MAX_AP_CANDIDATES);
        Self {
            remaining: MAX_AP_TOTAL_BYTES,
            recent_item_limit,
            max_requests,
            documents: HashMap::new(),
            terminal: None,
        }
    }

    pub(crate) fn recent_item_limit(&self) -> usize {
        usize::from(self.recent_item_limit.get())
    }

    /// Signed AP GET. The caller must enforce any more restrictive origin
    /// policy *before* calling this method. Collection page cycles are a
    /// traversal error even if the document is already in this cache.
    pub(crate) async fn get<T: FederationTransport + ?Sized>(
        &mut self,
        transport: &T,
        input: &Url,
    ) -> Result<Arc<RawDocument>, FederationError> {
        let url = safe_url(input.as_str())?;
        if let Some(error) = self.terminal {
            return Err(error);
        }
        if let Some(document) = self.documents.get(&url) {
            return document.clone();
        }
        if self.remaining == 0 || self.documents.len() >= self.max_requests {
            return Err(FederationError::ScanLimitReached);
        }
        let limit = self.remaining.min(MAX_AP_BODY_BYTES);
        // If cancelled or interrupted while receiving a body, we don't know
        // how many bytes arrived. Do not start another fetch on that budget.
        self.terminal = Some(FederationError::ScanLimitReached);
        let result = transport.get_ap_document(&url, true, limit).await;
        let exceeded = if limit < MAX_AP_BODY_BYTES {
            FederationError::ScanLimitReached
        } else {
            FederationError::BodyTooLarge
        };
        let result = match result {
            Ok(document) if document.url != url => Err(FederationError::UnsafeUrl),
            // Check our own accounting even with an injected transport.
            Ok(document) if document.bytes.len() > limit => Err(exceeded),
            Ok(document) => {
                self.remaining -= document.bytes.len();
                self.terminal = None;
                Ok(Arc::new(document))
            }
            // The transport checks status before reading a body. A missing
            // candidate may be skipped, but cannot be fetched repeatedly.
            Err(error @ FederationError::HttpStatus(_)) => {
                self.terminal = None;
                Err(error)
            }
            Err(FederationError::BodyTooLarge) => Err(exceeded),
            Err(error) => Err(error),
        };
        if let Err(error) = &result {
            if self.terminal.is_some() {
                self.terminal = Some(*error);
            }
        }
        self.documents.insert(url, result.clone());
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        transport::{DocumentFuture, JsonFuture},
        DEFAULT_RECENT_ITEM_LIMIT,
    };
    use std::sync::Mutex;

    struct Fixture {
        result: Result<usize, FederationError>,
        ignore_limit: bool,
        calls: Mutex<Vec<(Url, bool, usize)>>,
    }
    impl Fixture {
        fn new(result: Result<usize, FederationError>) -> Self {
            Self {
                result,
                ignore_limit: false,
                calls: Mutex::new(Vec::new()),
            }
        }
    }
    impl FederationTransport for Fixture {
        fn get_json<'a>(&'a self, _: &'a Url, _: bool) -> JsonFuture<'a> {
            panic!("AP budget must not use ordinary JSON")
        }
        fn get_ap_document<'a>(
            &'a self,
            url: &'a Url,
            signed: bool,
            limit: usize,
        ) -> DocumentFuture<'a> {
            self.calls
                .lock()
                .unwrap()
                .push((url.clone(), signed, limit));
            Box::pin(async move {
                let len = self.result?;
                if len > limit && !self.ignore_limit {
                    return Err(FederationError::BodyTooLarge);
                }
                Ok(RawDocument {
                    url: url.clone(),
                    media_type: Some("application/activity+json".into()),
                    bytes: vec![0; len],
                })
            })
        }
    }
    fn url(n: usize) -> Url {
        Url::parse(&format!("https://social.example.com/object/{n}")).unwrap()
    }

    #[tokio::test]
    async fn distinct_ap_documents_are_charged_and_references_are_deduplicated() {
        let len = 300 * 1024;
        let fixture = Fixture::new(Ok(len));
        let mut budget = FetchBudget::new(DEFAULT_RECENT_ITEM_LIMIT);
        let first = budget.get(&fixture, &url(1)).await.unwrap();
        let repeated = budget.get(&fixture, &url(1)).await.unwrap();
        assert!(Arc::ptr_eq(&first, &repeated));
        budget.get(&fixture, &url(2)).await.unwrap();
        assert_eq!(budget.remaining, MAX_AP_TOTAL_BYTES - 2 * len);
        assert_eq!(
            *fixture.calls.lock().unwrap(),
            vec![
                (url(1), true, MAX_AP_BODY_BYTES),
                (url(2), true, MAX_AP_BODY_BYTES)
            ]
        );
    }

    #[tokio::test]
    async fn budget_passes_remaining_limit_and_never_fetches_after_exhaustion() {
        let fixture = Fixture::new(Ok(4));
        let mut budget = FetchBudget::new(DEFAULT_RECENT_ITEM_LIMIT);
        // Simulate the remaining bytes after earlier successful documents.
        budget.remaining = 8;
        budget.get(&fixture, &url(1)).await.unwrap();
        budget.get(&fixture, &url(2)).await.unwrap();
        assert_eq!(budget.remaining, 0);
        assert!(matches!(
            budget.get(&fixture, &url(3)).await,
            Err(FederationError::ScanLimitReached)
        ));
        // A cached response is not a new fetch or another byte charge.
        budget.get(&fixture, &url(1)).await.unwrap();
        assert_eq!(
            *fixture.calls.lock().unwrap(),
            vec![(url(1), true, 8), (url(2), true, 4)]
        );
    }

    #[tokio::test]
    async fn aggregate_and_document_limits_are_distinct_and_fail_closed() {
        let mut oversized = Fixture::new(Ok(10));
        // Simulate a transport that neglects to enforce the supplied limit.
        oversized.ignore_limit = true;
        let mut budget = FetchBudget::new(DEFAULT_RECENT_ITEM_LIMIT);
        budget.remaining = 8;
        for n in 1..=2 {
            assert!(matches!(
                budget.get(&oversized, &url(n)).await,
                Err(FederationError::ScanLimitReached)
            ));
        }
        assert_eq!(oversized.calls.lock().unwrap().len(), 1);

        let oversized = Fixture::new(Ok(MAX_AP_BODY_BYTES + 1));
        let mut budget = FetchBudget::new(DEFAULT_RECENT_ITEM_LIMIT);
        assert!(matches!(
            budget.get(&oversized, &url(1)).await,
            Err(FederationError::BodyTooLarge)
        ));
        // Interrupted body reads cannot be "free" by dropping the document.
        assert!(matches!(
            budget.get(&oversized, &url(2)).await,
            Err(FederationError::BodyTooLarge)
        ));
        assert_eq!(oversized.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn status_misses_are_deduplicated_and_cache_size_is_bounded() {
        let missing = Fixture::new(Err(FederationError::HttpStatus(404)));
        let mut budget = FetchBudget::new(DEFAULT_RECENT_ITEM_LIMIT);
        let max_requests = budget.max_requests;
        assert_eq!(max_requests, 27);
        for n in 0..max_requests {
            for _ in 0..2 {
                assert!(matches!(
                    budget.get(&missing, &url(n)).await,
                    Err(FederationError::HttpStatus(404))
                ));
            }
        }
        assert!(matches!(
            budget.get(&missing, &url(max_requests)).await,
            Err(FederationError::ScanLimitReached)
        ));
        assert_eq!(missing.calls.lock().unwrap().len(), max_requests);
        assert_eq!(budget.documents.len(), max_requests);
        assert_eq!(budget.remaining, MAX_AP_TOTAL_BYTES);
    }

    #[test]
    fn request_cap_is_derived_from_the_nonzero_recent_item_window() {
        for (items, requests) in [(1, 7), (2, 10), (3, 13), (10, 27), (255, 517)] {
            let budget = FetchBudget::new(NonZeroU8::new(items).unwrap());
            assert_eq!(budget.recent_item_limit(), usize::from(items));
            assert_eq!(budget.max_requests, requests);
        }
    }
}
