use aws_sdk_s3::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};
use aws_sdk_s3::operation::copy_object::CopyObjectError;
use aws_sdk_s3::operation::delete_object::DeleteObjectError;
use aws_sdk_s3::operation::delete_objects::DeleteObjectsError;
use aws_sdk_s3::operation::get_object::GetObjectError;
use aws_sdk_s3::operation::list_objects_v2::ListObjectsV2Error;
use aws_sdk_s3::operation::put_object::PutObjectError;
use aws_sdk_s3::primitives::ByteStreamError;
use snafu::{Backtrace, Snafu};
use std::io;

#[derive(Snafu, Debug)]
#[snafu(visibility = "pub")]
pub enum Error {
    #[snafu(display("Io error: {}: {}", description, source))]
    Io {
        source: io::Error,
        description: String,
        backtrace: Backtrace,
    },
    /// Error originating from tokio::Delay
    #[snafu(display("Tokio timer error: {}", source))]
    Delay {
        source: tokio::time::error::Error,
        backtrace: Backtrace,
    },
    #[snafu(display("S3 operation timed out"))]
    Timeout {
        source: tokio::time::error::Elapsed,
    },
    #[snafu(display("Error listing objects in S3: {:?}", source))]
    ListObjectsV2 {
        source: SdkError<ListObjectsV2Error>,
    },
    #[snafu(display("Error deleting objects in S3: {:?}", source))]
    DeleteObjects {
        source: SdkError<DeleteObjectsError>,
    },
    DeleteObject {
        source: SdkError<DeleteObjectError>,
    },
    CopyObject {
        source: SdkError<CopyObjectError>,
    },
    #[snafu(display("GetObject s3://{}/{}: {:#?}", bucket, key, source))]
    GetObject {
        key: String,
        bucket: String,
        source: SdkError<GetObjectError>,
    },
    #[snafu(display("IO error: {}", source))]
    TokioIo {
        source: tokio::io::Error,
    },
    AnyError {
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    /// Error returned by the AWS SDK, classified to decide whether and how to retry.
    #[snafu(display("S3 error ({:?}): {}", class, DisplayErrorContext(source.as_ref())))]
    Sdk {
        source: Box<dyn std::error::Error + Send + Sync>,
        class: ErrorClass,
    },

    /// DeleteObjects succeeded as a request, but S3 reported errors for some of the keys.
    #[snafu(display(
        "DeleteObjects failed for {} key(s) ({:?}), first: {:?}",
        errors.len(),
        class,
        errors.first()
    ))]
    DeleteObjectsPartial {
        errors: Vec<KeyError>,
        class: ErrorClass,
    },

    /// The size of an object differs from its listed size, i.e. it changed since it was listed.
    #[snafu(display(
        "s3://{}/{}: listed with {} bytes, but GetObject returned {:?} bytes",
        bucket,
        key,
        expected,
        actual
    ))]
    SizeMismatch {
        bucket: String,
        key: String,
        expected: u64,
        actual: Option<i64>,
    },

    #[snafu(display("Downloading objects: missing key or size property"))]
    MissingKeyOrSize,
    #[snafu(display("Downloading objects: missing content_length property"))]
    MissingContentLength,

    // AWS SDK Errors
    #[snafu(display("S3 'put object' error on key '{}': {}", key, source))]
    PutObject {
        source: SdkError<PutObjectError>,
        key: String,
        backtrace: Backtrace,
    },

    #[snafu(display("Error listing objects in S3: {:?}", source))]
    NewListObjectsV2 {
        source: SdkError<ListObjectsV2Error>,
    },

    #[snafu(display("Error deleting objects in S3: {:?}", source))]
    NewDeleteObjects {
        source: SdkError<DeleteObjectsError>,
    },
    NewDeleteObject {
        source: SdkError<DeleteObjectError>,
    },
    NewCopyObject {
        source: SdkError<CopyObjectError>,
    },
    #[snafu(display("GetObject s3://{}/{}: {:#?}", bucket, key, source))]
    NewGetObject {
        key: String,
        bucket: String,
        source: SdkError<GetObjectError>,
    },
}

/// How an error should be treated by the retry algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// S3 asks us to slow down (e.g. `503 SlowDown`). Retried with a long backoff, which also
    /// pauses all other requests of the same `S3Algo`.
    Throttling,
    /// Likely to succeed on retry (timeouts, IO errors, 5xx).
    Transient,
    /// Retrying will not help (e.g. `AccessDenied`, `NoSuchKey`, local IO errors).
    Permanent,
}

/// Error reported by S3 for a single key, e.g. in a DeleteObjects response.
#[derive(Debug, Clone)]
pub struct KeyError {
    pub key: Option<String>,
    pub code: Option<String>,
    pub message: Option<String>,
}

const THROTTLING_CODES: &[&str] = &[
    "SlowDown",
    "Throttling",
    "ThrottlingException",
    "ThrottledException",
    "RequestThrottled",
    "RequestThrottledException",
    "TooManyRequestsException",
    "RequestLimitExceeded",
    "BandwidthLimitExceeded",
    "LimitExceededException",
    "PriorRequestNotComplete",
];
const TRANSIENT_CODES: &[&str] = &[
    "InternalError",
    "ServiceUnavailable",
    "RequestTimeout",
    "RequestTimeoutException",
];

/// Classify an S3 error from its error code and/or HTTP status.
pub fn classify(code: Option<&str>, status: Option<u16>) -> ErrorClass {
    if let Some(code) = code {
        if THROTTLING_CODES.contains(&code) {
            return ErrorClass::Throttling;
        }
        if TRANSIENT_CODES.contains(&code) {
            return ErrorClass::Transient;
        }
    }
    match status {
        Some(429) | Some(503) => ErrorClass::Throttling,
        Some(500) | Some(502) | Some(504) => ErrorClass::Transient,
        _ => ErrorClass::Permanent,
    }
}

fn classify_sdk_error<T: ProvideErrorMetadata>(err: &SdkError<T>) -> ErrorClass {
    match err {
        SdkError::ServiceError(e) => classify(err.code(), Some(e.raw().status().as_u16())),
        SdkError::ConstructionFailure(_) => ErrorClass::Permanent,
        SdkError::DispatchFailure(e) if e.is_user() => ErrorClass::Permanent,
        _ => ErrorClass::Transient,
    }
}

impl Error {
    pub fn class(&self) -> ErrorClass {
        match self {
            Error::Timeout { .. } => ErrorClass::Transient,
            Error::Sdk { class, .. } | Error::DeleteObjectsPartial { class, .. } => *class,
            _ => ErrorClass::Permanent,
        }
    }
}

impl<T> From<SdkError<T>> for Error
where
    T: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    fn from(err: SdkError<T>) -> Self {
        Self::Sdk {
            class: classify_sdk_error(&err),
            source: Box::new(err),
        }
    }
}

impl From<ByteStreamError> for Error {
    fn from(err: ByteStreamError) -> Self {
        Self::AnyError {
            source: Box::new(err),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use snafu::GenerateBacktrace;
    #[test]
    fn error_traits() {
        fn foo<T: Send>(_: T) {}
        foo(Error::Io {
            source: io::Error::from_raw_os_error(1),
            description: "hello".into(),
            backtrace: Backtrace::generate(),
        });
    }
}
