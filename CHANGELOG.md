# Changelog

## 0.8.0 - 2026-12-09

### Added
- `ListObjects::copy_all`, `move_all` and `move_to_prefix`.
- Two-phase move: `ListObjects::collect` (→ `ListedObjects`), `S3Algo::copy_listed` (copies
  exactly a listed snapshot, conditional on ETags) and `S3Algo::delete_keys` (optionally
  conditional on ETags, via `DeleteKey`). `CopiedObject` is now public.
- `S3Algo::stream_copy_listed`: like `copy_listed`, but GETs with a source `S3Algo` and streams
  each body into a PUT with the destination, for when no single identity can read the source and
  write the destination. `Error::SizeMismatch`.
- Proper handling of S3 throttling (`SlowDown`): long backoff, during which all requests of the
  `S3Algo` pause.
- Jitter on retry backoffs.
- `ErrorClass` and `Error::class()`, `no_sdk_retries()`.
- Config: `AlgorithmConfig::{retry_backoff, throttle_backoff, max_retry_backoff}`,
  `Config::delete_parallelization`.

### Changed (breaking)
- SDK errors are now `Error::Sdk` instead of `Error::AnyError`.
- `delete_all` returns `Error::DeleteObjectsPartial` when S3 fails to delete some keys
  (previously ignored).
- New public fields in `Config` and `AlgorithmConfig`.
- Only retryable errors are retried (e.g. not `AccessDenied` or local IO errors).
- The AWS SDK's own retries are disabled for requests that `s3-algo` retries itself.
- `delete_all` concurrency is bounded by `Config::delete_parallelization` (was unbounded).

### Fixed
- `delete_all` retries keys that S3 reported as failed within a successful response.
- Copying keys with special characters.
- `ListObjects` from `list_prefix` did not store the prefix.

## 0.7.5 - 2026-11-12
- Update AWS SDK; `retriable_s3_client` and `testing_sdk_client` use `BehaviorVersion::v2026_11_10`.
- Remove unused dependencies.

## 0.7.4 - 2026-02-12
- Download objects concurrently (`Config::download_parallelization`).
