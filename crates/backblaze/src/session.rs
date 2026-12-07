//! Authorization and retry for the B2 native API.
//!
//! Everything here follows Backblaze's own rules, from the b2_authorize_account,
//! b2_get_upload_url and b2_upload_file reference pages and the "integration
//! checklist" (<https://www.backblaze.com/docs/cloud-storage-integration-checklist>):
//!
//! - An account token "is valid for at most 24 hours". On `bad_auth_token` or
//!   `expired_auth_token` (both 401) you authorize again. `unauthorized` (also
//!   401) is different: the token is fine but lacks permission, so it is never
//!   retried.
//! - An upload URL and its token are "valid for 24 hours or until the endpoint
//!   rejects an upload", and "can be used by only one thread at a time", though
//!   serial reuse is fine. On a connection failure, 408, any 5xx, or an
//!   expired/bad token, you get a *new* upload URL and retry at once, without
//!   backing off; Backblaze recommends trying five URLs before giving up.
//!   A 429 is retried with back-off.
//! - Other calls that fail with 408, 429, 5xx or a connection problem are
//!   retried with exponential back-off starting at one second.
//!
//! One deviation: the checklist says to honour `Retry-After` on 429/503. The
//! low-level `api` module does not surface response headers, so this always
//! uses the exponential schedule instead.

use std::future::Future;
use std::time::{Duration, Instant};

use reqwest::Client;
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::api::{
    b2_authorize_account, b2_get_upload_url, B2AuthorizeAccount, B2Error, B2GetUploadUrl,
};

/// Re-authorize before B2's 24-hour limit, so a long download never starts on a
/// token that is about to expire.
const MAX_TOKEN_AGE: Duration = Duration::from_hours(20);

/// Attempts for a call that keeps failing transiently: back-offs of 1, 2, 4
/// and 8 seconds between them.
const MAX_ATTEMPTS: u32 = 5;

/// "Backblaze recommends that you write your code to try five different upload
/// URLs before you report an error."
const MAX_UPLOAD_ATTEMPTS: u32 = 5;

/// Idle upload URLs kept for reuse. Each serves one upload at a time, so this
/// only needs to cover the usual number of concurrent uploads.
const MAX_POOLED_UPLOAD_URLS: usize = 16;

/// What a failed B2 call calls for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retry {
    /// The token went stale: authorize again (or, for an upload, get a new
    /// upload URL) and retry.
    Reauthorize,
    /// 429: slow down and retry.
    TooManyRequests,
    /// 408, 5xx, or the connection failed: retry.
    Transient,
    /// Anything else, including `unauthorized`, `not_found` and the caps.
    Fatal,
}

pub(crate) fn classify(e: &B2Error) -> Retry {
    match e {
        B2Error::BadAuthToken(_) | B2Error::ExpiredAuthToken(_) => Retry::Reauthorize,
        // Includes a body that would not parse, e.g. an HTML 502 from a proxy.
        B2Error::Network(_) | B2Error::ServiceUnavailable(_) => Retry::Transient,
        B2Error::Unknown(body) => match body.status {
            // Every 401 with a body has one of the codes above, so this one had
            // none (a `HEAD`) and could be a stale token: authorize again, once.
            401 => Retry::Reauthorize,
            429 => Retry::TooManyRequests,
            408 | 500..=599 => Retry::Transient,
            _ => Retry::Fatal,
        },
        B2Error::NotFound(_)
        | B2Error::BadBucketId(_)
        | B2Error::BadRequest(_)
        | B2Error::Unauthorized(_)
        | B2Error::StorageCapExceeded(_) => Retry::Fatal,
    }
}

/// 1s, 2s, 4s, 8s, ...
fn backoff(attempt: u32) -> Duration {
    Duration::from_secs(1 << (attempt.saturating_sub(1)).min(6))
}

/// A logged-in B2 account: the cached authorization, a pool of upload URLs,
/// and the retry rules above. Shared by every caller in the process.
pub(crate) struct Session {
    client: Client,
    key_id: String,
    application_key: String,
    /// The current authorization, and when it was obtained.
    account: Mutex<Option<(B2AuthorizeAccount, Instant)>>,
    upload_urls: std::sync::Mutex<Vec<B2GetUploadUrl>>,
}

impl Session {
    pub(crate) fn new(client: Client, key_id: String, application_key: String) -> Self {
        Self {
            client,
            key_id,
            application_key,
            account: Mutex::new(None),
            upload_urls: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn client(&self) -> &Client {
        &self.client
    }

    /// The current authorization, obtaining a new one if there is none or it
    /// is getting old. The lock is held across the authorize call, so a burst
    /// of callers after an expiry authorizes once, not once each.
    async fn account(&self) -> Result<B2AuthorizeAccount, B2Error> {
        let mut current = self.account.lock().await;
        if let Some((account, at)) = &*current {
            if at.elapsed() < MAX_TOKEN_AGE {
                return Ok(account.clone());
            }
        }
        debug!("authorizing with Backblaze B2");
        let account =
            b2_authorize_account(&self.client, &self.key_id, &self.application_key).await?;
        *current = Some((account.clone(), Instant::now()));
        Ok(account)
    }

    /// Drop `stale`'s authorization, unless another caller already replaced it:
    /// when several calls fail on the same stale token, only the first throws
    /// it away.
    async fn invalidate(&self, stale: &B2AuthorizeAccount) {
        let mut current = self.account.lock().await;
        if current
            .as_ref()
            .is_some_and(|(a, _)| a.authorizationToken == stale.authorizationToken)
        {
            *current = None;
        }
    }

    /// Run any call except an upload: re-authorize once if B2 says the token
    /// went stale, and back off and retry transient failures.
    pub(crate) async fn call<T, F, Fut>(&self, mut op: F) -> Result<T, B2Error>
    where
        F: FnMut(B2AuthorizeAccount) -> Fut,
        Fut: Future<Output = Result<T, B2Error>>,
    {
        let mut reauthorized = false;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let result = match self.account().await {
                Ok(account) => match op(account.clone()).await {
                    Err(e) if classify(&e) == Retry::Reauthorize && !reauthorized => {
                        warn!(error = %e, "B2 token went stale, authorizing again");
                        self.invalidate(&account).await;
                        reauthorized = true;
                        attempt -= 1;
                        continue;
                    }
                    result => result,
                },
                Err(e) => Err(e),
            };
            match result {
                Err(e)
                    if matches!(classify(&e), Retry::Transient | Retry::TooManyRequests)
                        && attempt < MAX_ATTEMPTS =>
                {
                    let delay = backoff(attempt);
                    warn!(error = %e, attempt, ?delay, "B2 call failed, retrying");
                    tokio::time::sleep(delay).await;
                }
                result => return result,
            }
        }
    }

    /// Run an upload to `bucket_id`. `op` is given an upload URL and must be
    /// able to run more than once, sending the whole body each time.
    pub(crate) async fn upload<F, Fut>(&self, bucket_id: &str, mut op: F) -> Result<(), B2Error>
    where
        F: FnMut(B2GetUploadUrl) -> Fut,
        Fut: Future<Output = Result<(), B2Error>>,
    {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let url = if let Some(url) = self.take_upload_url(bucket_id) {
                url
            } else {
                let client = &self.client;
                self.call(
                    |account| async move { b2_get_upload_url(client, &account, bucket_id).await },
                )
                .await?
            };
            match op(url.clone()).await {
                Ok(()) => {
                    self.return_upload_url(url);
                    return Ok(());
                }
                Err(e) if attempt < MAX_UPLOAD_ATTEMPTS => match classify(&e) {
                    Retry::TooManyRequests => {
                        // The URL is fine; B2 wants us to slow down.
                        self.return_upload_url(url);
                        let delay = backoff(attempt);
                        warn!(error = %e, attempt, ?delay, "B2 upload throttled, retrying");
                        tokio::time::sleep(delay).await;
                    }
                    Retry::Reauthorize | Retry::Transient => {
                        // Drop this URL and retry at once on a fresh one.
                        warn!(error = %e, attempt, "B2 upload failed, retrying on a new upload URL");
                    }
                    Retry::Fatal => return Err(e),
                },
                Err(e) => return Err(e),
            }
        }
    }

    fn take_upload_url(&self, bucket_id: &str) -> Option<B2GetUploadUrl> {
        let mut urls = self.upload_urls.lock().ok()?;
        let i = urls.iter().position(|u| u.bucketId == bucket_id)?;
        Some(urls.swap_remove(i))
    }

    fn return_upload_url(&self, url: B2GetUploadUrl) {
        if let Ok(mut urls) = self.upload_urls.lock() {
            if urls.len() < MAX_POOLED_UPLOAD_URLS {
                urls.push(url);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::B2ErrorBody;

    fn body(status: usize, code: &str) -> B2Error {
        B2ErrorBody {
            status,
            code: code.to_string(),
            message: String::new(),
        }
        .into()
    }

    #[test]
    fn classifies_like_the_integration_checklist() {
        assert_eq!(
            classify(&body(401, "expired_auth_token")),
            Retry::Reauthorize
        );
        assert_eq!(classify(&body(401, "bad_auth_token")), Retry::Reauthorize);
        // A valid token without permission: re-authorizing would not help.
        assert_eq!(classify(&body(401, "unauthorized")), Retry::Fatal);
        // A bodiless 401 (from a HEAD) might be a stale token.
        assert_eq!(classify(&body(401, "unknown")), Retry::Reauthorize);
        assert_eq!(
            classify(&body(429, "too_many_requests")),
            Retry::TooManyRequests
        );
        assert_eq!(
            classify(&body(503, "service_unavailable")),
            Retry::Transient
        );
        assert_eq!(classify(&body(500, "internal_error")), Retry::Transient);
        assert_eq!(classify(&body(408, "request_timeout")), Retry::Transient);
        assert_eq!(classify(&body(404, "not_found")), Retry::Fatal);
        assert_eq!(classify(&body(400, "bad_request")), Retry::Fatal);
        assert_eq!(classify(&body(403, "storage_cap_exceeded")), Retry::Fatal);
        assert_eq!(
            classify(&body(403, "transaction_cap_exceeded")),
            Retry::Fatal
        );
    }

    /// A session whose upload-URL pool holds `n` URLs for bucket "b", so
    /// `upload` never has to ask B2 for one.
    fn session_with_urls(n: usize) -> Session {
        let session = Session::new(Client::new(), String::new(), String::new());
        for i in 0..n {
            session.return_upload_url(B2GetUploadUrl {
                bucketId: "b".to_string(),
                uploadUrl: format!("url{i}"),
                authorizationToken: String::new(),
            });
        }
        session
    }

    /// Run `upload`, failing each attempt with whatever `outcome` says, and
    /// return the result and the URLs tried, in order.
    async fn upload_with(
        session: &Session,
        outcome: impl Fn(usize) -> Result<(), B2Error>,
    ) -> (Result<(), B2Error>, Vec<String>) {
        let tried = std::sync::Mutex::new(Vec::new());
        let result = session
            .upload("b", |url| {
                let mut tried = tried.lock().unwrap();
                tried.push(url.uploadUrl);
                let r = outcome(tried.len());
                async move { r }
            })
            .await;
        (result, tried.into_inner().unwrap())
    }

    #[tokio::test]
    async fn upload_tries_five_different_urls_then_gives_up() {
        let session = session_with_urls(5);
        let (result, tried) =
            upload_with(&session, |_| Err(body(503, "service_unavailable"))).await;
        assert!(result.is_err());
        let distinct: std::collections::BTreeSet<_> = tried.iter().collect();
        assert_eq!(distinct.len(), 5, "{tried:?}");
        // A URL that failed is never handed out again.
        assert!(session.take_upload_url("b").is_none());
    }

    #[tokio::test]
    async fn upload_drops_a_stale_url_and_keeps_the_one_that_worked() {
        let session = session_with_urls(2);
        let (result, tried) = upload_with(&session, |n| {
            if n == 1 {
                Err(body(401, "expired_auth_token"))
            } else {
                Ok(())
            }
        })
        .await;
        result.unwrap();
        assert_eq!(tried.len(), 2);
        assert_ne!(tried[0], tried[1]);
        let kept = session.take_upload_url("b").unwrap();
        assert_eq!(kept.uploadUrl, tried[1]);
        assert!(session.take_upload_url("b").is_none());
    }

    #[tokio::test]
    async fn upload_does_not_retry_a_fatal_error() {
        let session = session_with_urls(5);
        let (result, tried) = upload_with(&session, |_| Err(body(401, "unauthorized"))).await;
        assert!(matches!(result, Err(B2Error::Unauthorized(_))));
        assert_eq!(tried.len(), 1);
    }

    #[test]
    fn backoff_doubles_from_one_second() {
        let delays: Vec<u64> = (1..=5).map(|a| backoff(a).as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16]);
    }
}
