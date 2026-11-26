use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Maximum number of simultaneous upload requests
    pub copy_parallelization: usize,

    /// Maximum number of simultaneous download requests
    pub download_parallelization: usize,

    /// Maximum number of simultaneous DeleteObjects requests (each deleting up to 1000 objects)
    /// in `delete_all`. Note that S3 allows ~3500 deleted objects per second per prefix.
    pub delete_parallelization: usize,

    pub algorithm: AlgorithmConfig,

    /// The "unit" of a delete request is number of objects
    pub delete_requests: SpecificTimings,

    /// NOTE: For now, `put_request` is used both in S3 `get`, `put` and `copy` operations.
    /// Reason: We don't know if it's worth it with different configurations for these operations
    /// that all have a duration that depends on the number of bytes of the objects in question.
    /// The "unit" for such requests are number of bytes.
    pub put_requests: SpecificTimings,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            copy_parallelization: 20,
            download_parallelization: 20,
            delete_parallelization: 4,
            algorithm: Default::default(),
            delete_requests: SpecificTimings {
                seconds_per_unit: 0.2,
                minimum_units_for_estimation: 10,
            },
            put_requests: SpecificTimings {
                seconds_per_unit: 1.0 / 1_000_000.0, // 1 MBPS = 1e-06 seconds per MB
                minimum_units_for_estimation: 10,
            },
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlgorithmConfig {
    /// The base timeout which will always be there (an estimate of RTT)
    pub base_timeout: f64,

    /// Timeout is set to a fraction of expected upload time (> 1.0)
    pub timeout_fraction: f64,

    /// Every retry, the timeout is multiplied by backoff (> 1.0)
    pub backoff: f64,

    /// Number of times to retry a single request before giving up
    pub n_retries: usize,

    /// Initial backoff (seconds) before retrying after a transient error (timeout, 5xx, ...).
    /// Doubles with each retry, up to `max_retry_backoff`, with random jitter.
    #[serde(default = "default_retry_backoff")]
    pub retry_backoff: f64,

    /// Initial backoff (seconds) after S3 throttled a request (`SlowDown`). Doubles with each
    /// retry, up to `max_retry_backoff`, with random jitter. All other requests of the same
    /// `S3Algo` are paused during this backoff, too.
    #[serde(default = "default_throttle_backoff")]
    pub throttle_backoff: f64,

    /// Maximum backoff (seconds) between retries.
    #[serde(default = "default_max_retry_backoff")]
    pub max_retry_backoff: f64,

    /// To estimate the upload speed incrementally, we use an exponential average:
    /// `new_avg_speed = avg_power * new_speed + (1 - avg_power) * avg_speed`.
    ///
    /// Thus, between 0.0 and 1.0, closer to 1.0 means that newer data points have
    /// more significance.
    pub avg_power: f64,
}
impl Default for AlgorithmConfig {
    fn default() -> Self {
        Self {
            base_timeout: 0.5,
            timeout_fraction: 1.5,
            backoff: 1.5,
            n_retries: 8,
            avg_power: 0.7,
            retry_backoff: default_retry_backoff(),
            throttle_backoff: default_throttle_backoff(),
            max_retry_backoff: default_max_retry_backoff(),
        }
    }
}
fn default_retry_backoff() -> f64 {
    0.1
}
fn default_throttle_backoff() -> f64 {
    1.0
}
fn default_max_retry_backoff() -> f64 {
    20.0
}

/// These settings are specific to the kind of operation we do. For example delete or put in S3.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpecificTimings {
    /// The initial estimate of extra timeout per unit (byte or object)
    pub seconds_per_unit: f64,
    /// The amount of units in a request, below which it does not affect estimation
    pub minimum_units_for_estimation: usize,
}

impl SpecificTimings {
    /// Sane default setting for when the size is number of bytes
    pub fn default_for_bytes() -> Self {
        Self {
            seconds_per_unit: 1.0 / 1_000_000.0,   // 1 MBPS
            minimum_units_for_estimation: 500_000, // 500 KB
        }
    }
    /// Sane default setting for when the size is number of objects
    pub fn default_for_objects() -> Self {
        Self {
            seconds_per_unit: 0.2,
            minimum_units_for_estimation: 2,
        }
    }
}

// DRAFT
//
// Now, we don't have "avg_min_bytes". Because... we will just substract the assumed constant
// anyway.
// What if the assumption is wrong?
// Well, it should be rather small anyway. It is exclusively thought to be the RTT...
// If the substraction is negative after all...? Then... idk

// put_timeout_per_byte..?
//  should configure it as an assumed MBPS just like before. expected_upload_speed.
// delete_timeout_per_object..?
//  quite straight-forward seconds per object
