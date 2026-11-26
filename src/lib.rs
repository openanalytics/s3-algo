//! # S3 high-performance algorithms
//! High-performance algorithms for batch operations in Amazon S3.
//!
//! https://docs.aws.amazon.com/AmazonS3/latest/dev/optimizing-performance-guidelines.html
//!
//! - Upload multiple files with `S3Algo::upload_files`.
//! - List files with `S3Algo::s3_list_objects` or `S3Algo::s3_list_prefix`,
//! and then execute deletion or copy on all the files.

use crate::timeout::*;
use aws_config::default_provider::credentials::DefaultCredentialsChain;
use aws_config::meta::region::RegionProviderChain;
use aws_config::BehaviorVersion;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::Client;
use futures::future::{Future, TryFutureExt};
use futures::prelude::*;
use futures::stream;
use futures_retry::{FutureRetry, RetryPolicy};
use futures_stopwatch::try_stopwatch;
use snafu::futures::TryFutureExt as S;
use snafu::ResultExt;
use std::marker::Unpin;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

mod config;
pub mod err;
mod list_actions;
mod upload;

pub use list_actions::*;
pub use upload::*;
pub mod timeout;
pub use config::*;
pub use err::{Error, ErrorClass};

#[cfg(test)]
mod test;

/// Entry point of the algorithms.
///
/// Requests issued by the algorithms (upload, copy, delete) are retried by `S3Algo` itself, with
/// adaptive timeouts. The AWS SDK's own retries are disabled for those requests (per request -
/// the given `Client` is not modified), so that there is a single retry loop.
///
/// Clones share the throttling state: when S3 responds with `SlowDown`, all requests issued by
/// this `S3Algo` (and its clones) pause.
#[derive(Clone)]
pub struct S3Algo {
    s3: Client,
    config: Config,
    throttle: Arc<Throttle>,
}
impl S3Algo {
    pub fn new(s3: Client) -> Self {
        Self::with_config(s3, Config::default())
    }
    pub fn with_config(s3: Client, config: Config) -> Self {
        Self {
            s3,
            config,
            throttle: Default::default(),
        }
    }
}

/// Per-request config override (`.customize().config_override(..)`) that disables the SDK's
/// retries, as `s3_request` does the retrying.
pub fn no_sdk_retries() -> aws_sdk_s3::config::Builder {
    aws_sdk_s3::config::Builder::new().retry_config(RetryConfig::disabled())
}

/// Shared state that lets all concurrent requests back off together when S3 throttles us.
/// Without it, only the throttled request would back off, while the others keep hammering S3.
#[derive(Default, Debug)]
pub(crate) struct Throttle {
    paused_until: std::sync::Mutex<Option<tokio::time::Instant>>,
}
impl Throttle {
    fn pause_for(&self, duration: Duration) {
        let until = tokio::time::Instant::now() + duration;
        let mut paused_until = self.paused_until.lock().unwrap();
        if paused_until.is_none_or(|current| current < until) {
            *paused_until = Some(until);
        }
    }
    async fn wait(&self) {
        loop {
            let until = *self.paused_until.lock().unwrap();
            let now = tokio::time::Instant::now();
            match until {
                Some(until) if until > now => {
                    // Jitter, so that the paused requests don't all resume at the same instant
                    let jitter = (until - now).mul_f64(0.5 * fastrand::f64());
                    tokio::time::sleep_until(until + jitter).await;
                }
                _ => return,
            }
        }
    }
}

/// Exponential backoff with "equal jitter": a random duration in `[d/2, d]`, where `d` doubles
/// with every failed attempt (`attempt` is 1 for the first failure).
fn retry_backoff(cfg: &AlgorithmConfig, class: ErrorClass, attempt: usize) -> Duration {
    let base = match class {
        ErrorClass::Throttling => cfg.throttle_backoff,
        _ => cfg.retry_backoff,
    };
    let exp = (attempt.max(1) - 1).min(30) as i32;
    let d = (base * 2f64.powi(exp)).min(cfg.max_retry_backoff);
    Duration::from_secs_f64(d * (0.5 + 0.5 * fastrand::f64()))
}

/// Result of a single S3 request.
#[derive(Debug, Clone, Copy)]
pub struct RequestReport {
    /// The number of this request in a series of multiple requests (0 if not applicable)
    pub seq: usize,
    /// Size of request - in bytes or in number of objects, depending on the type of request.
    pub size: usize,
    /// The total time including all retries
    pub total_time: Duration,
    /// The time of the successful request
    pub success_time: Duration,
    /// Number of attempts. A value of `1` means no retries - success on first attempt.
    pub attempts: usize,
    /// Estimated sec/unit that was used in this request. Useful for
    /// debugging the upload algorithm and not much more.
    pub est: f64,
}

/// Issue a single S3 request, with retries and appropriate timeouts using sane defaults.
/// Basically an easier, less general version of `s3_request`.
///
/// `extra_initial_timeout`: initial timeout of request (will increase with backoff) added to
/// `cfg.base_timeout`. It can be set to 0 if the S3 operation is a small one, but if the operation
/// size depends on for example a byte count or object count, set it to something that depends on
/// that.
///
/// To avoid nested retries, consider disabling the SDK's retries for the request with
/// `.customize().config_override(no_sdk_retries())`.
pub async fn s3_single_request<F, G, R>(
    future_factory: F,
    extra_initial_timeout_s: f64,
) -> Result<(RequestReport, R), Error>
where
    F: Fn() -> G + Unpin + Clone + Send + Sync + 'static,
    G: Future<Output = Result<R, Error>> + Send,
{
    // Configure a one-time Timeout that gives the desired initial_timeout_s on first try.
    // We tell `s3_request` that the request is of size `1`
    let cfg = AlgorithmConfig {
        n_retries: 10,
        ..Default::default()
    };
    let timeout = TimeoutState::new(
        cfg.clone(),
        SpecificTimings {
            seconds_per_unit: extra_initial_timeout_s,
            minimum_units_for_estimation: 0, // doesn't matter
        },
    );

    s3_request(
        move || {
            let factory = future_factory.clone();
            async move { Ok((factory(), 1)) }
        },
        |_, size| size,
        cfg,
        Arc::new(Mutex::new(timeout)),
        Default::default(),
    )
    .await
}

/// Every request to S3 should be issued with `s3_request`, which puts the appropriate timeouts and
/// retries the request, as well as times it.
///
/// `future_factory` is a bit funky, being a closure that returns a future that resolves to another
/// future. We need the closure F to run the request multiple times. Its return type G is a future
/// because it might need to for example open a file using async, which might then be used in H to
/// stream from the file...
/// This is needed so that we can get e.g. the length of the file before streaming to S3.
///
/// `get_size(report, expected)`: get the real size of the request. For some types of requests
/// (e.g. DeleteObjects/PutObject), we know the size upfront, so real size = expected.
/// For others (ListObjectsV2), we need to result of the action to know the size.
/// The size returned from this function is only used to construct the `RequestReport`, which in
/// turn is only useful for eventual progress closures. So the existence of `get_size` parameter is
/// due to the feature of monitoring progress.
///
/// The "expected" size returned by `future_factory` on the other hand is needed to calculate the
/// timeout.
///
/// Retries depend on [`Error::class`](err::Error::class): permanent errors are not retried,
/// transient errors are retried after a short backoff, and throttling errors (`SlowDown`) after a
/// long backoff, during which all other requests sharing `throttle` are paused too.
/// The timeout only applies to the request itself, not to the backoff.
pub(crate) async fn s3_request<F, G, H, T, R, S>(
    future_factory: F,
    get_size: S,
    cfg: AlgorithmConfig,
    timeout: Arc<Mutex<T>>,
    throttle: Arc<Throttle>,
) -> Result<(RequestReport, R), Error>
where
    F: Fn() -> G + Unpin + Clone + Send + Sync + 'static,
    G: Future<Output = Result<(H, usize), Error>> + Send,
    H: Future<Output = Result<R, Error>> + Send,
    S: Fn(&R, usize) -> usize + Unpin + Clone + Send + Sync + 'static,
    T: timeout::Timeout,
{
    let mut attempts1 = 0;
    let mut attempts2 = 0;
    let throttle2 = throttle.clone();
    try_stopwatch(
        // Time the entire file upload (across all retries)
        FutureRetry::new(
            // Future factory - creates a future that reads file while uploading it
            move || {
                let (future_factory, timeout, get_size, throttle) = (
                    future_factory.clone(),
                    timeout.clone(),
                    get_size.clone(),
                    throttle.clone(),
                );

                async move {
                    attempts1 += 1;
                    throttle.wait().await;
                    let (request, expected_size) = future_factory().await?;
                    let (est, timeout_value) = {
                        let t = timeout.lock().await;
                        (t.get_estimate(), t.get_timeout(expected_size, attempts1))
                    };
                    try_stopwatch(
                        tokio::time::timeout(timeout_value, request)
                            .with_context(|| err::Timeout {})
                            .map(|result| result.and_then(|x| x)), // flatten the Result<Result<(), err>, timeout err>
                    )
                    .map_ok(move |(response, success_time)| {
                        let real_size = get_size(&response, expected_size);
                        (response, success_time, real_size, est)
                    })
                    .await
                }
            },
            // retry function
            move |e: Error| {
                attempts2 += 1;
                let class = e.class();
                if class == ErrorClass::Permanent || attempts2 > cfg.n_retries {
                    RetryPolicy::ForwardError(e)
                } else {
                    let backoff = retry_backoff(&cfg, class, attempts2);
                    if class == ErrorClass::Throttling {
                        throttle2.pause_for(backoff);
                    }
                    RetryPolicy::WaitRetry(backoff)
                }
            },
        ),
    )
    .await
    .map(
        move |(((response, success_time, size, est), attempts), total_time)| {
            (
                RequestReport {
                    seq: 0,
                    size,
                    total_time,
                    success_time,
                    attempts,
                    est,
                },
                response,
            )
        },
    )
    .map_err(|(err, _attempts)| err)
}

pub async fn retriable_s3_client() -> Client {
    let retry_config = RetryConfig::standard()
        .with_max_attempts(3)
        .with_initial_backoff(Duration::from_secs(10));

    let region_provider = RegionProviderChain::default_provider();
    let sdk_config = aws_config::defaults(BehaviorVersion::v2026_11_10())
        .region(region_provider)
        .load()
        .await;

    let mut s3_config_builder = aws_sdk_s3::config::Builder::from(&sdk_config);
    s3_config_builder.set_retry_config(Some(retry_config));

    aws_sdk_s3::Client::from_conf(s3_config_builder.build())
}

pub async fn testing_sdk_client() -> Client {
    let retry_config = RetryConfig::standard()
        .with_max_attempts(3)
        .with_initial_backoff(Duration::from_secs(10));

    let credentials_provider = DefaultCredentialsChain::builder()
        .profile_name("testing")
        .build()
        .await;
    let region_provider = RegionProviderChain::first_try("EuWest1");
    let sdk_config = aws_config::defaults(BehaviorVersion::v2026_11_10())
        .region(region_provider)
        .endpoint_url("http://localhost:9000")
        .credentials_provider(credentials_provider)
        .load()
        .await;

    let mut s3_config_builder = aws_sdk_s3::config::Builder::from(&sdk_config);
    s3_config_builder.set_retry_config(Some(retry_config));
    s3_config_builder.set_force_path_style(Some(true));

    Client::from_conf(s3_config_builder.build())
}
