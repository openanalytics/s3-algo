use super::*;
use aws_sdk_s3::operation::copy_object::builders::CopyObjectFluentBuilder;
use aws_sdk_s3::operation::list_objects_v2::ListObjectsV2Output;
use aws_sdk_s3::operation::put_object::builders::PutObjectFluentBuilder;
use aws_sdk_s3::primitives::{ByteStream, DateTime, DateTimeFormat};
use aws_sdk_s3::types::{Delete, Object, ObjectIdentifier, ObjectStorageClass};
use aws_smithy_types_convert::stream::PaginationStreamExt;
use futures::future::{ok, BoxFuture};
use futures::stream::{BoxStream, Stream};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io;

/// A stream that can list objects, and (using member functions) delete or copy listed files.
pub struct ListObjects<S> {
    s3: Client,
    config: Config,
    throttle: Arc<Throttle>,
    bucket: String,
    /// Common prefix (as requested) of the listed objects. Empty string if all objects were
    /// requestd.
    prefix: String,
    stream: S,
}
impl<S> ListObjects<S>
where
    S: Stream<Item = Result<ListObjectsV2Output, Error>> + Sized + Send + 'static,
{
    pub fn boxed(
        self,
    ) -> ListObjects<Pin<Box<dyn Stream<Item = Result<ListObjectsV2Output, Error>> + Send>>> {
        ListObjects {
            s3: self.s3,
            config: self.config,
            throttle: self.throttle,
            bucket: self.bucket,
            stream: self.stream.boxed(),
            prefix: self.prefix,
        }
    }

    /// Calls an async closure on all the individual objects of the list operation
    pub async fn process<P, F>(self, f: P) -> Result<(), Error>
    where
        P: Fn(Object) -> F + Clone,
        F: Future<Output = ()>,
    {
        let ListObjects {
            stream, prefix: _, ..
        } = self;
        stream
            .try_filter_map(|response| ok(response.contents))
            .map_ok(|x| stream::iter(x).map(Ok))
            .try_flatten()
            .try_for_each_concurrent(None, move |object| {
                let f = f.clone();
                async move {
                    f(object).await;
                    Ok(())
                }
            })
            .await
    }
    /// Download all listed objects - returns a stream of the contents.
    /// Used as a basis for other `download_all_*` functions.
    /// Note: This function filters out archived objects (GLACIER, DEEP_ARCHIVE) that cannot be
    /// downloaded directly via GetObject and must first be restored via RestoreObject.
    pub fn download_all_stream(
        self,
    ) -> impl Stream<Item = Result<(String, ByteStream, Option<i64>), Error>> {
        self.download_all_stream_internal(None::<fn() -> Pin<Box<dyn Future<Output = ()> + Send>>>)
    }

    /// Internal implementation with optional hook for testing
    fn download_all_stream_internal<F, Fut>(
        self,
        pre_download_hook: Option<F>,
    ) -> impl Stream<Item = Result<(String, ByteStream, Option<i64>), Error>>
    where
        F: Fn() -> Fut + Send + Clone + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let ListObjects {
            s3,
            config,
            bucket,
            stream,
            prefix: _,
            throttle: _,
        } = self;
        let download_parallelization = config.download_parallelization;

        stream
            .try_filter_map(|response| ok(response.contents))
            .map_ok(|x| stream::iter(x).map(Ok))
            .try_flatten()
            .try_filter_map(|obj| {
                // Filter out archived objects that cannot be downloaded directly
                let is_archived = matches!(
                    obj.storage_class(),
                    Some(ObjectStorageClass::Glacier) | Some(ObjectStorageClass::DeepArchive)
                );

                if is_archived {
                    ok(None)
                } else {
                    let Object { key, size, .. } = obj;
                    if let Some(key) = key {
                        ok(Some((key, size)))
                    } else {
                        ok(None)
                    }
                }
            })
            .map_ok(move |(key, _size)| {
                let (s3, bucket) = (s3.clone(), bucket.clone());
                let hook = pre_download_hook.clone();
                async move {
                    // Call hook before download (for testing)
                    if let Some(ref h) = hook {
                        h().await;
                    }

                    let output = s3
                        .get_object()
                        .bucket(bucket.clone())
                        .key(key.clone())
                        .send()
                        .await
                        .context(err::GetObject {
                            key: key.clone(),
                            bucket,
                        })?;
                    Ok((key, output.body, output.content_length))
                }
                .boxed()
            })
            .try_buffer_unordered(download_parallelization)
    }

    pub fn download_all_to_vec(self) -> impl Stream<Item = Result<(String, Vec<u8>), Error>> {
        self.download_all_stream()
            .and_then(|(key, body, _)| async move {
                let mut contents = vec![];
                io::copy(&mut body.into_async_read(), &mut contents)
                    .await
                    .context(err::TokioIo)?;
                Ok((key, contents))
            })
    }

    /*
    /// Download all listed objects to file system.
    /// UNIMPLEMENTED.
    pub fn download_all(self) -> impl Future<Output = Result<(), Error>> {
        // TODO use download_all_stream
        ok(unimplemented!())
    }
    */

    /// Delete all listed objects.
    ///
    /// With the two arguments, you can implement a detailed real-time progress report of both how
    /// many files have been listed, and how many files have been deleted.
    ///
    /// `list_progress`: Closure that is given number of files listed as argument. Is called
    /// several times, one for each batch of files listed.
    /// `delete_progress`: Closure that is given RequestReport of a delete request. The `size`
    /// field refers to the number of fields deleted.
    ///
    /// Up to `config.delete_parallelization` DeleteObjects requests run concurrently. If S3
    /// reports errors for individual keys (e.g. `SlowDown` or `InternalError`), only those keys
    /// are retried. Keys that can't be deleted (e.g. `AccessDenied`) result in an
    /// `Error::DeleteObjectsPartial`.
    pub fn delete_all<P1, P2, F1, F2>(
        self,
        list_progress: P1,
        delete_progress: P2,
    ) -> impl Future<Output = Result<(), Error>>
    where
        P1: Fn(usize) -> F1 + Clone + Send + Sync + 'static,
        P2: Fn(RequestReport) -> F2 + Clone + Send + Sync + 'static,
        F1: Future<Output = ()> + Send + 'static,
        F2: Future<Output = ()> + Send + 'static,
    {
        // For each ListObjectsV2Output, send a request to delete all the listed objects
        let ListObjects {
            s3,
            config,
            throttle,
            bucket,
            stream,
            prefix: _,
        } = self;
        let timeout = Arc::new(Mutex::new(TimeoutState::new(
            config.algorithm.clone(),
            config.delete_requests.clone(),
        )));
        let algorithm = config.algorithm.clone();
        stream
            .map_ok(move |object| {
                let (s3, bucket, timeout, throttle, algorithm) = (
                    s3.clone(),
                    bucket.clone(),
                    timeout.clone(),
                    throttle.clone(),
                    algorithm.clone(),
                );
                let (delete_progress, list_progress) =
                    (delete_progress.clone(), list_progress.clone());
                let objects = object
                    .contents
                    .unwrap_or_default() // unwrap or empty Vec
                    .iter()
                    .filter_map(|obj| {
                        obj.key
                            .as_ref()
                            .map(|key| DeleteKey::from(key.as_str()).into_identifier())
                    })
                    .collect::<Vec<_>>();
                let n_objects = objects.len();

                async move {
                    list_progress(n_objects).await;
                    if n_objects == 0 {
                        return Ok(());
                    }
                    let report =
                        delete_batch(s3, bucket, objects, algorithm, timeout, throttle).await?;
                    delete_progress(report).await;
                    Ok(())
                }
                .boxed()
            })
            .try_buffer_unordered(config.delete_parallelization)
            .try_for_each(|()| ok(()))
    }

    /// Flatten into a stream of Objects.
    pub fn flatten(self) -> impl Stream<Item = Result<Object, Error>> {
        self.stream
            .try_filter_map(|response| ok(response.contents))
            .map_ok(|x| stream::iter(x).map(Ok))
            .try_flatten()
    }

    /// Filter objects by key name before performing operations.
    /// This is useful to exclude specific files (e.g., "archive.zip") before downloading.
    pub fn filter_keys<F>(
        self,
        predicate: F,
    ) -> ListObjects<impl Stream<Item = Result<ListObjectsV2Output, Error>> + Sized + Send>
    where
        F: Fn(&str) -> bool + Clone + Send + 'static,
    {
        let filtered_stream = self.stream.map_ok(move |mut response| {
            if let Some(contents) = response.contents.as_mut() {
                contents.retain(|obj| obj.key().map(|k| predicate(k)).unwrap_or(false));
            }
            response
        });

        ListObjects {
            s3: self.s3,
            config: self.config,
            throttle: self.throttle,
            bucket: self.bucket,
            prefix: self.prefix,
            stream: filtered_stream,
        }
    }

    /// Copy all listed objects (server-side, with `CopyObject`), to a different S3 location as
    /// defined by `dest_bucket` and `mapping`. If `dest_bucket` is `None`, objects are copied
    /// within the same bucket.
    ///
    /// Works like [`S3Algo::upload_files`]: up to `config.copy_parallelization` requests are in
    /// flight at any time, each with an adaptive timeout (estimated from the throughput of
    /// previous copies, in bytes) and retries with backoff.
    ///
    /// `mapping`: maps a source key to a destination key.
    /// `progress`: called after each successful copy. `RequestReport::size` is the size of the
    /// object in bytes.
    /// `default_request`: constructs the default request - the fields `copy_source`, `bucket`
    /// and `key` are overwritten.
    ///
    /// Note: `CopyObject` only supports objects up to 5 GB.
    pub async fn copy_all<F, P, Fut, R>(
        self,
        dest_bucket: Option<String>,
        mapping: F,
        progress: P,
        default_request: R,
    ) -> Result<(), Error>
    where
        F: Fn(&str) -> String + Clone + Send + Sync + 'static,
        P: Fn(RequestReport) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
        R: Fn(&Client) -> CopyObjectFluentBuilder + Clone + Unpin + Sync + Send + 'static,
    {
        self.copy_all_stream(dest_bucket, mapping, default_request)
            .try_for_each(move |copied| progress(copied.report).map(Ok))
            .await
    }

    /// Like [`copy_all`](Self::copy_all), but deletes each source object once it has been
    /// successfully copied. `progress` is called after each object is both copied and deleted,
    /// with the `RequestReport` of the copy request.
    ///
    /// Listing, copying and deleting are interleaved: each source object is deleted right after
    /// its own copy. If the operation fails or is interrupted, the objects are split between
    /// source and destination; objects that appear under the prefix while the move is running
    /// may or may not be moved. For a move that touches only an exact snapshot and deletes
    /// nothing until everything has been copied, use [`ListObjects::collect`],
    /// [`S3Algo::copy_listed`] and [`S3Algo::delete_keys`].
    pub async fn move_all<F, P, Fut, R>(
        self,
        dest_bucket: Option<String>,
        mapping: F,
        progress: P,
        default_request: R,
    ) -> Result<(), Error>
    where
        F: Fn(&str) -> String + Clone + Send + Sync + 'static,
        P: Fn(RequestReport) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
        R: Fn(&Client) -> CopyObjectFluentBuilder + Clone + Unpin + Sync + Send + 'static,
    {
        let s3 = self.s3.clone();
        let src_bucket = self.bucket.clone();
        let dest_bucket = dest_bucket.unwrap_or_else(|| src_bucket.clone());
        let parallelization = self.config.copy_parallelization;
        let algorithm = self.config.algorithm.clone();
        let throttle = self.throttle.clone();
        let timeout_state = Arc::new(Mutex::new(TimeoutState::new(
            self.config.algorithm.clone(),
            self.config.delete_requests.clone(),
        )));

        self.copy_all_stream(Some(dest_bucket.clone()), mapping, default_request)
            .map_ok(move |copied| {
                let (s3, src_bucket, timeout_state, algorithm, throttle) = (
                    s3.clone(),
                    src_bucket.clone(),
                    timeout_state.clone(),
                    algorithm.clone(),
                    throttle.clone(),
                );
                let is_same_object = src_bucket == dest_bucket && copied.src_key == copied.dest_key;
                async move {
                    // Never delete the source if it is also the destination.
                    if !is_same_object {
                        let key = copied.src_key.clone();
                        let (report, ()) = s3_request(
                            move || {
                                let request = s3
                                    .delete_object()
                                    .bucket(&src_bucket)
                                    .key(&key)
                                    .customize()
                                    .config_override(no_sdk_retries());
                                async move {
                                    Ok((
                                        async move {
                                            request.send().await.map(drop).map_err(Error::from)
                                        },
                                        1,
                                    ))
                                }
                            },
                            |_, size| size,
                            algorithm,
                            timeout_state.clone(),
                            throttle,
                        )
                        .await?;
                        timeout_state.lock().await.update(&report);
                    }
                    Ok(copied.report)
                }
                .boxed()
            })
            .try_buffer_unordered(parallelization)
            .try_for_each(move |report| progress(report).map(Ok))
            .await
    }

    /// Move all listed objects by substituting their common prefix (the prefix given to
    /// [`S3Algo::list_prefix`]) with `new_prefix`. See [`move_all`](Self::move_all) for the
    /// semantics on failure, and for the two-phase alternative.
    pub async fn move_to_prefix<P, Fut, R>(
        self,
        dest_bucket: Option<String>,
        new_prefix: String,
        progress: P,
        default_request: R,
    ) -> Result<(), Error>
    where
        P: Fn(RequestReport) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
        R: Fn(&Client) -> CopyObjectFluentBuilder + Clone + Unpin + Sync + Send + 'static,
    {
        let old_prefix = self.prefix.clone();
        let substitute_prefix = move |source: &str| {
            format!(
                "{}{}",
                new_prefix,
                source.strip_prefix(old_prefix.as_str()).unwrap_or(source)
            )
        };
        self.move_all(dest_bucket, substitute_prefix, progress, default_request)
            .await
    }

    /// Collect the complete listing into memory, draining all pages.
    ///
    /// Together with [`S3Algo::copy_listed`] and [`S3Algo::delete_keys`], this allows operating
    /// on an exact snapshot of the listed objects: objects added under the prefix after the
    /// listing are not touched.
    pub async fn collect(self) -> Result<ListedObjects, Error> {
        let ListObjects {
            bucket,
            prefix,
            stream,
            ..
        } = self;
        let objects = listed_objects(stream).try_collect().await?;
        Ok(ListedObjects {
            bucket,
            prefix,
            objects,
        })
    }

    /// Copies all listed objects with up to `copy_parallelization` concurrent requests, yielding
    /// one `CopiedObject` per successful copy (in order of completion). Shared by `copy_all` and
    /// `move_all`.
    fn copy_all_stream<F, R>(
        self,
        dest_bucket: Option<String>,
        mapping: F,
        default_request: R,
    ) -> impl Stream<Item = Result<CopiedObject, Error>> + Send
    where
        F: Fn(&str) -> String + Clone + Send + Sync + 'static,
        R: Fn(&Client) -> CopyObjectFluentBuilder + Clone + Unpin + Sync + Send + 'static,
    {
        let ListObjects {
            s3,
            config,
            throttle,
            bucket,
            stream,
            prefix: _,
        } = self;
        let dest_bucket = dest_bucket.unwrap_or_else(|| bucket.clone());
        let objects = listed_objects(stream).map_ok(move |obj| {
            let dest_key = mapping(&obj.key);
            (obj, dest_key)
        });
        copy_stream(
            CopyContext {
                s3,
                config,
                throttle,
                src_bucket: bucket,
                dest_bucket,
                if_match: false,
            },
            objects,
            default_request,
        )
    }
}

/// One object of a [`ListedObjects`] snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedObject {
    pub key: String,
    /// Size in bytes.
    pub size: u64,
    pub e_tag: Option<String>,
    pub storage_class: Option<ObjectStorageClass>,
}

impl ListedObject {
    fn from_object(obj: Object) -> Option<Self> {
        Some(ListedObject {
            key: obj.key?,
            size: obj.size.unwrap_or(0).max(0) as u64,
            e_tag: obj.e_tag,
            storage_class: obj.storage_class,
        })
    }
}

/// A complete, in-memory listing of the objects under a prefix. See [`ListObjects::collect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedObjects {
    pub bucket: String,
    /// The prefix that was listed. Empty string if the whole bucket was listed.
    pub prefix: String,
    pub objects: Vec<ListedObject>,
}

impl ListedObjects {
    /// Total size of all objects, in bytes.
    pub fn total_size(&self) -> u64 {
        self.objects.iter().map(|o| o.size).sum()
    }
}

/// A successfully copied object.
#[derive(Debug, Clone)]
pub struct CopiedObject {
    pub src_key: String,
    pub dest_key: String,
    /// Size in bytes.
    pub size: u64,
    /// ETag of the source object, as listed.
    pub src_e_tag: Option<String>,
    /// Report of the copy request. `RequestReport::size` is the size of the object in bytes.
    pub report: RequestReport,
}

/// A key to delete with [`S3Algo::delete_keys`], optionally conditional on its ETag.
///
/// Converting from a `String`/`&str` gives an unconditional delete. Converting from a
/// [`CopiedObject`] (its source key) or a [`ListedObject`] includes the ETag, so that S3 refuses
/// to delete the object if it has been overwritten since it was listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteKey {
    pub key: String,
    pub e_tag: Option<String>,
}

impl DeleteKey {
    fn into_identifier(self) -> ObjectIdentifier {
        ObjectIdentifier::builder()
            .key(self.key)
            .set_e_tag(self.e_tag)
            .build()
            .expect("key is set")
    }
}

impl From<String> for DeleteKey {
    fn from(key: String) -> Self {
        DeleteKey { key, e_tag: None }
    }
}
impl From<&str> for DeleteKey {
    fn from(key: &str) -> Self {
        DeleteKey::from(key.to_owned())
    }
}
impl From<&CopiedObject> for DeleteKey {
    fn from(copied: &CopiedObject) -> Self {
        DeleteKey {
            key: copied.src_key.clone(),
            e_tag: copied.src_e_tag.clone(),
        }
    }
}
impl From<CopiedObject> for DeleteKey {
    fn from(copied: CopiedObject) -> Self {
        DeleteKey {
            key: copied.src_key,
            e_tag: copied.src_e_tag,
        }
    }
}
impl From<&ListedObject> for DeleteKey {
    fn from(obj: &ListedObject) -> Self {
        DeleteKey {
            key: obj.key.clone(),
            e_tag: obj.e_tag.clone(),
        }
    }
}

fn listed_objects<S>(stream: S) -> impl Stream<Item = Result<ListedObject, Error>> + Send
where
    S: Stream<Item = Result<ListObjectsV2Output, Error>> + Send,
{
    stream
        .try_filter_map(|response| ok(response.contents))
        .map_ok(|x| stream::iter(x).map(Ok))
        .try_flatten()
        .try_filter_map(|obj| ok(ListedObject::from_object(obj)))
}

struct CopyContext {
    s3: Client,
    config: Config,
    throttle: Arc<Throttle>,
    src_bucket: String,
    dest_bucket: String,
    /// Send `x-amz-copy-source-if-match` with the listed ETag, so that only the listed version
    /// of each object is copied.
    if_match: bool,
}

/// An `(object, dest_key)` to copy.
type CopyTarget = (ListedObject, String);

/// Adaptive timeout state for copies. The unit is the object size in bytes.
fn copy_timeout(config: &Config) -> Arc<Mutex<TimeoutState>> {
    Arc::new(Mutex::new(TimeoutState::new(
        config.algorithm.clone(),
        config.put_requests.clone(),
    )))
}

/// Run `copy_one(object, dest_key)` for each target with up to `parallelization` copies in
/// flight, yielding one `CopiedObject` per successful copy (in order of completion), numbered by
/// `report.seq`. Successful reports update `timeout_state`.
fn copy_pipeline<St, C>(
    objects: St,
    parallelization: usize,
    timeout_state: Arc<Mutex<TimeoutState>>,
    copy_one: C,
) -> impl Stream<Item = Result<CopiedObject, Error>> + Send
where
    St: Stream<Item = Result<CopyTarget, Error>> + Send,
    C: Fn(&ListedObject, &str) -> BoxFuture<'static, Result<RequestReport, Error>> + Send,
{
    objects
        .map_ok(move |(obj, dest_key)| {
            copy_one(&obj, &dest_key).map_ok(move |report| CopiedObject {
                src_key: obj.key,
                dest_key,
                size: obj.size,
                src_e_tag: obj.e_tag,
                report,
            })
        })
        .try_buffer_unordered(parallelization)
        .zip(stream::iter(0..))
        .map(|(result, i)| result.map(|copied| (i, copied)))
        .and_then(move |(i, mut copied)| {
            let timeout_state = timeout_state.clone();
            async move {
                copied.report.seq = i;
                timeout_state.lock().await.update(&copied.report);
                Ok(copied)
            }
        })
}

/// Copy each `(object, dest_key)` server-side with `CopyObject`, with up to
/// `copy_parallelization` concurrent requests, yielding one `CopiedObject` per successful copy
/// (in order of completion).
fn copy_stream<St, R>(
    ctx: CopyContext,
    objects: St,
    default_request: R,
) -> impl Stream<Item = Result<CopiedObject, Error>> + Send
where
    St: Stream<Item = Result<CopyTarget, Error>> + Send,
    R: Fn(&Client) -> CopyObjectFluentBuilder + Clone + Unpin + Sync + Send + 'static,
{
    let CopyContext {
        s3,
        config,
        throttle,
        src_bucket,
        dest_bucket,
        if_match,
    } = ctx;
    let timeout_state = copy_timeout(&config);
    let algorithm = config.algorithm.clone();
    let timeout_state2 = timeout_state.clone();

    copy_pipeline(
        objects,
        config.copy_parallelization,
        timeout_state,
        move |obj, dest_key| {
            let copy_source = format!("{}/{}", src_bucket, encode_copy_source_key(&obj.key));
            let if_match = if if_match { obj.e_tag.clone() } else { None };
            let size = obj.size;
            let (s3, dest_bucket, dest_key, default) = (
                s3.clone(),
                dest_bucket.clone(),
                dest_key.to_owned(),
                default_request.clone(),
            );
            s3_request(
                move || {
                    let request = default(&s3)
                        .copy_source(&copy_source)
                        .set_copy_source_if_match(if_match.clone())
                        .bucket(&dest_bucket)
                        .key(&dest_key)
                        .customize()
                        .config_override(no_sdk_retries());
                    async move {
                        Ok((
                            async move { request.send().await.map(drop).map_err(Error::from) },
                            size as usize,
                        ))
                    }
                },
                |_, size| size,
                algorithm.clone(),
                timeout_state2.clone(),
                throttle.clone(),
            )
            .map_ok(|(report, ())| report)
            .boxed()
        },
    )
}

/// The `(object, dest_key)` pairs to copy from `listed` to `dest_bucket`: all listed objects,
/// except those whose destination is the object itself.
fn copy_targets<F>(listed: &ListedObjects, dest_bucket: &str, mapping: F) -> Vec<CopyTarget>
where
    F: Fn(&str) -> String,
{
    let same_bucket = dest_bucket == listed.bucket;
    listed
        .objects
        .iter()
        .filter_map(|obj| {
            let dest_key = mapping(&obj.key);
            (!same_bucket || dest_key != obj.key).then(|| (obj.clone(), dest_key))
        })
        .collect()
}

/// Feed `targets` to the copy stream built by `copy`, calling `progress` for each successful
/// copy. On the first error, no new targets are fed, but copies already in flight are completed
/// (and reported to `progress`) before the first error is returned.
async fn copy_until_error<S, P, Fut>(
    targets: Vec<CopyTarget>,
    copy: impl FnOnce(BoxStream<'static, Result<CopyTarget, Error>>) -> S,
    progress: P,
) -> Result<Vec<CopiedObject>, Error>
where
    S: Stream<Item = Result<CopiedObject, Error>> + Send + 'static,
    P: Fn(CopiedObject) -> Fut,
    Fut: Future<Output = ()>,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    let failed = Arc::new(AtomicBool::new(false));
    let failed2 = failed.clone();
    let objects = stream::iter(targets.into_iter().map(Ok))
        .take_while(move |_| future::ready(!failed2.load(Ordering::SeqCst)))
        .boxed();
    let mut results = copy(objects).boxed();

    let mut copied = Vec::new();
    let mut first_error = None;
    while let Some(result) = results.next().await {
        match result {
            Ok(obj) => {
                progress(obj.clone()).await;
                copied.push(obj);
            }
            Err(e) => {
                failed.store(true, Ordering::SeqCst);
                first_error.get_or_insert(e);
            }
        }
    }
    match first_error {
        Some(e) => Err(e),
        None => Ok(copied),
    }
}

/// One attempt of a streaming copy: GET `src_bucket/obj.key` with `src` (conditional on the
/// listed ETag), and stream the body into `request` (a PUT with the destination bucket set).
async fn stream_copy_object(
    src: Client,
    src_bucket: String,
    obj: ListedObject,
    dest_key: String,
    request: PutObjectFluentBuilder,
) -> Result<(), Error> {
    let got = src
        .get_object()
        .bucket(&src_bucket)
        .key(&obj.key)
        .set_if_match(obj.e_tag.clone())
        .customize()
        .config_override(no_sdk_retries())
        .send()
        .await?;
    let size = obj.size as i64;
    if got.content_length != Some(size) {
        return Err(Error::SizeMismatch {
            bucket: src_bucket,
            key: obj.key,
            expected: obj.size,
            actual: got.content_length,
        });
    }
    let mut request = request.key(dest_key).content_length(size);
    if let Some(v) = got.content_type {
        request = request.content_type(v);
    }
    if let Some(v) = got.content_encoding {
        request = request.content_encoding(v);
    }
    if let Some(v) = got.content_disposition {
        request = request.content_disposition(v);
    }
    if let Some(v) = got.content_language {
        request = request.content_language(v);
    }
    if let Some(v) = got.cache_control {
        request = request.cache_control(v);
    }
    if let Some(v) = got
        .expires_string
        .and_then(|s| DateTime::from_str(&s, DateTimeFormat::HttpDate).ok())
    {
        request = request.expires(v);
    }
    if let Some(v) = got.metadata.filter(|m| !m.is_empty()) {
        request = request.set_metadata(Some(v));
    }
    request
        .body(got.body)
        .customize()
        .config_override(no_sdk_retries())
        .send()
        .await?;
    Ok(())
}

/// Delete `objects` (at most 1000) with one DeleteObjects request, retrying keys that fail.
async fn delete_batch(
    s3: Client,
    bucket: String,
    objects: Vec<ObjectIdentifier>,
    algorithm: AlgorithmConfig,
    timeout: Arc<Mutex<TimeoutState>>,
    throttle: Arc<Throttle>,
) -> Result<RequestReport, Error> {
    let n_objects = objects.len();
    // Objects not yet deleted; shrinks if S3 reports errors for only some keys
    let remaining = Arc::new(std::sync::Mutex::new(objects));
    let (report, ()) = s3_request(
        move || {
            let (s3, bucket, remaining) = (s3.clone(), bucket.clone(), remaining.clone());
            let objects = remaining.lock().unwrap().clone();
            let n = objects.len();
            async move { Ok((delete_objects(s3, bucket, objects, remaining), n)) }
        },
        move |_, _| n_objects,
        algorithm,
        timeout.clone(),
        throttle,
    )
    .await?;
    timeout.lock().await.update(&report);
    Ok(report)
}

/// The `x-amz-copy-source` header must be URL-encoded. Keep `/` so that key "directories" are
/// preserved.
const COPY_SOURCE_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'/');

fn encode_copy_source_key(key: &str) -> String {
    utf8_percent_encode(key, COPY_SOURCE_ENCODE_SET).to_string()
}

/// Send one DeleteObjects request. S3 may respond with success but report errors for individual
/// keys - in that case, `remaining` is narrowed down to the failed keys (so that a retry only
/// deletes those), and an error is returned.
async fn delete_objects(
    s3: Client,
    bucket: String,
    objects: Vec<ObjectIdentifier>,
    remaining: Arc<std::sync::Mutex<Vec<ObjectIdentifier>>>,
) -> Result<(), Error> {
    let output = s3
        .delete_objects()
        .bucket(bucket)
        .delete(
            Delete::builder()
                .set_objects(Some(objects))
                .quiet(true)
                .build()
                .unwrap(), // unwrap: shouldn't fail building because the keys come from S3
        )
        .customize()
        .config_override(no_sdk_retries())
        .send()
        .await?;
    let errors = output.errors();
    if errors.is_empty() {
        return Ok(());
    }
    let failed = errors
        .iter()
        .filter_map(|e| e.key())
        .collect::<std::collections::HashSet<_>>();
    remaining
        .lock()
        .unwrap()
        .retain(|obj| failed.contains(obj.key()));
    let classes = errors
        .iter()
        .map(|e| err::classify(e.code(), None))
        .collect::<Vec<_>>();
    let class = if classes.contains(&ErrorClass::Permanent) {
        ErrorClass::Permanent
    } else if classes.contains(&ErrorClass::Throttling) {
        ErrorClass::Throttling
    } else {
        ErrorClass::Transient
    };
    Err(Error::DeleteObjectsPartial {
        errors: errors
            .iter()
            .map(|e| err::KeyError {
                key: e.key.clone(),
                code: e.code.clone(),
                message: e.message.clone(),
            })
            .collect(),
        class,
    })
}

impl<S> Stream for ListObjects<S>
where
    S: Stream<Item = Result<ListObjectsV2Output, Error>> + Sized + Send + Unpin,
{
    type Item = Result<ListObjectsV2Output, Error>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.stream).poll_next(cx)
    }
}

impl S3Algo {
    /// List objects of a bucket.
    pub fn list_prefix(
        &self,
        bucket: String,
        prefix: Option<String>,
    ) -> ListObjects<impl Stream<Item = Result<ListObjectsV2Output, Error>> + Sized + Send> {
        self.list_prefix_paged(bucket, prefix, None)
    }

    /// `list_prefix` with a custom page size (used by tests to force pagination).
    pub(crate) fn list_prefix_paged(
        &self,
        bucket: String,
        prefix: Option<String>,
        max_keys: Option<i32>,
    ) -> ListObjects<impl Stream<Item = Result<ListObjectsV2Output, Error>> + Sized + Send> {
        // TODO: Reintroduce retry and timeout

        let stream = self
            .s3
            .list_objects_v2()
            .bucket(bucket.clone())
            .set_prefix(prefix.clone())
            .set_max_keys(max_keys)
            .into_paginator()
            .send();
        let stream = PaginationStreamExt::into_stream_03x(stream)
            // Turn into a stream of Objects
            .map_err(|source| Error::ListObjectsV2 { source });

        ListObjects {
            s3: self.s3.clone(),
            config: self.config.clone(),
            throttle: self.throttle.clone(),
            stream,
            bucket,
            prefix: prefix.unwrap_or_default(),
        }
    }

    /// Copy exactly the objects of `src` (server-side, with `CopyObject`) to the location given
    /// by `dest_bucket` (`None`: same bucket as `src`) and `mapping` (source key → destination
    /// key). Concurrency, adaptive timeouts and retries work as in [`ListObjects::copy_all`].
    ///
    /// Together with [`ListObjects::collect`] and [`S3Algo::delete_keys`], this gives a
    /// two-phase move that only ever touches the listed objects, and never deletes a source
    /// object before *all* objects have been copied:
    ///
    /// ```no_run
    /// # use s3_algo::*;
    /// # async fn example(algo: S3Algo) -> Result<(), Error> {
    /// let listed = algo
    ///     .list_prefix("bucket".into(), Some("staging/".into()))
    ///     .collect()
    ///     .await?;
    /// let copied = algo
    ///     .copy_listed(
    ///         &listed,
    ///         None,
    ///         |key| key.replacen("staging/", "final/", 1),
    ///         |_copied| async {},
    ///         |client| client.copy_object(),
    ///     )
    ///     .await?;
    /// algo.delete_keys("bucket".into(), &copied, |_report| async {})
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Each copy is conditional on the listed ETag (`x-amz-copy-source-if-match`), so an object
    /// that is overwritten after listing makes the copy fail rather than copying a different
    /// version.
    ///
    /// Objects whose destination is the object itself (same bucket and key) are skipped and not
    /// part of the result.
    ///
    /// Returns the copied objects in order of completion. `progress` is called after each
    /// successful copy. On the first error, no new copies are started, but copies already in
    /// flight are completed (and reported to `progress`) before the error is returned - so
    /// `progress` sees every object that may exist at the destination, e.g. for a rollback.
    ///
    /// `default_request`: constructs the default request - the fields `copy_source`,
    /// `copy_source_if_match`, `bucket` and `key` are overwritten.
    ///
    /// Objects in archive storage classes (e.g. `GLACIER`) can't be copied without restoring
    /// them first; they make the operation fail. `CopyObject` only supports objects up to 5 GB.
    pub async fn copy_listed<F, P, Fut, R>(
        &self,
        src: &ListedObjects,
        dest_bucket: Option<String>,
        mapping: F,
        progress: P,
        default_request: R,
    ) -> Result<Vec<CopiedObject>, Error>
    where
        F: Fn(&str) -> String,
        P: Fn(CopiedObject) -> Fut,
        Fut: Future<Output = ()>,
        R: Fn(&Client) -> CopyObjectFluentBuilder + Clone + Unpin + Sync + Send + 'static,
    {
        let dest_bucket = dest_bucket.unwrap_or_else(|| src.bucket.clone());
        let targets = copy_targets(src, &dest_bucket, mapping);
        let ctx = CopyContext {
            s3: self.s3.clone(),
            config: self.config.clone(),
            throttle: self.throttle.clone(),
            src_bucket: src.bucket.clone(),
            dest_bucket,
            if_match: true,
        };
        copy_until_error(
            targets,
            |objects| copy_stream(ctx, objects, default_request),
            progress,
        )
        .await
    }

    /// Like [`copy_listed`](Self::copy_listed), but the bytes go through this process: each
    /// object is downloaded with `src` and the body is streamed directly into a `PutObject` with
    /// `self`. Use this when no single identity can both read the source and write the
    /// destination. Nothing is staged on disk, and objects are never buffered whole in memory:
    /// memory use is bounded by the SDK's buffers times `copy_parallelization`.
    ///
    /// `self` is the destination: its client issues the PUTs, and its `Config` is used
    /// (`copy_parallelization`, and `put_requests` timings with the object size as unit). `src`
    /// is the source: its client issues the GETs.
    ///
    /// The semantics are those of `copy_listed`: exactly the objects of `listed` are copied, to
    /// `dest_bucket` and `mapping(src_key)`; objects whose destination is the object itself are
    /// skipped; the result and the `progress` calls are the same, including on error (copies in
    /// flight are completed and reported to `progress` before the first error is returned).
    ///
    /// Each GET is conditional on the listed ETag (`If-Match`), so an object that is overwritten
    /// after listing makes the copy fail rather than copying a different version. The size
    /// returned by the GET must also equal the listed size (`Error::SizeMismatch`).
    ///
    /// One attempt is a GET followed by a PUT: a streamed body can't be replayed, so a failed PUT
    /// is retried by redoing the GET. The timeout covers both requests. Throttling (`SlowDown`)
    /// from either request pauses the requests of `self` (the destination); in addition, each
    /// attempt waits for any pause of `src` before starting.
    ///
    /// The PUT is built by `default_request`; `bucket`, `key`, `body` and `content_length` are
    /// overwritten, and so are `content_type`, `content_encoding`, `content_disposition`,
    /// `content_language`, `cache_control`, `expires` and the user `metadata` when the source
    /// object has them. Tags, ACLs and the storage class are not copied (the storage class comes
    /// from `default_request`).
    ///
    /// The SDK computes its default request checksum (CRC32) for the PUT: as the body is streamed,
    /// it is sent with `aws-chunked` encoding and a trailing checksum. This works with AWS and
    /// MinIO; for stores that don't support it, set `request_checksum_calculation` to
    /// `WhenRequired` in the destination client's config.
    ///
    /// Objects in archive storage classes (e.g. `GLACIER`) can't be downloaded without restoring
    /// them first; they make the operation fail. A single `PutObject` only supports objects up
    /// to 5 GB.
    pub async fn stream_copy_listed<F, P, Fut, R>(
        &self,
        src: &S3Algo,
        listed: &ListedObjects,
        dest_bucket: String,
        mapping: F,
        progress: P,
        default_request: R,
    ) -> Result<Vec<CopiedObject>, Error>
    where
        F: Fn(&str) -> String,
        P: Fn(CopiedObject) -> Fut,
        Fut: Future<Output = ()>,
        R: Fn(&Client) -> PutObjectFluentBuilder + Clone + Unpin + Sync + Send + 'static,
    {
        let targets = copy_targets(listed, &dest_bucket, mapping);
        let timeout_state = copy_timeout(&self.config);
        let algorithm = self.config.algorithm.clone();
        let (dest, throttle) = (self.s3.clone(), self.throttle.clone());
        let (src_s3, src_throttle) = (src.s3.clone(), src.throttle.clone());
        let src_bucket = listed.bucket.clone();
        let timeout_state2 = timeout_state.clone();
        let copy_one = move |obj: &ListedObject, dest_key: &str| {
            let (obj, dest_key, size) = (obj.clone(), dest_key.to_owned(), obj.size as usize);
            let (src_s3, src_throttle, src_bucket) =
                (src_s3.clone(), src_throttle.clone(), src_bucket.clone());
            let (dest, dest_bucket, default) =
                (dest.clone(), dest_bucket.clone(), default_request.clone());
            s3_request(
                move || {
                    let copy = stream_copy_object(
                        src_s3.clone(),
                        src_bucket.clone(),
                        obj.clone(),
                        dest_key.clone(),
                        default(&dest).bucket(&dest_bucket),
                    );
                    let src_throttle = src_throttle.clone();
                    async move {
                        src_throttle.wait().await;
                        Ok((copy, size))
                    }
                },
                |_, size| size,
                algorithm.clone(),
                timeout_state2.clone(),
                throttle.clone(),
            )
            .map_ok(|(report, ())| report)
            .boxed()
        };
        let parallelization = self.config.copy_parallelization;
        copy_until_error(
            targets,
            |objects| copy_pipeline(objects, parallelization, timeout_state, copy_one),
            progress,
        )
        .await
    }

    /// Delete exactly the given keys from `bucket`, with DeleteObjects requests of up to 1000
    /// keys each, and up to `config.delete_parallelization` requests in flight. Keys that S3
    /// reports as failed (e.g. `SlowDown`) are retried; keys that can't be deleted result in an
    /// `Error::DeleteObjectsPartial`. Duplicate keys are deleted once.
    ///
    /// `keys` can be plain keys (`String`/`&str`), or [`CopiedObject`]s / [`ListedObject`]s, in
    /// which case the delete is conditional on the listed ETag: S3 refuses to delete an object
    /// that was overwritten since it was listed, and the result is a
    /// `DeleteObjectsPartial` error (code `PreconditionFailed`). Note that S3-compatible stores
    /// (e.g. MinIO) may ignore the ETag condition.
    ///
    /// `progress` is called after each DeleteObjects request, with `RequestReport::size` being
    /// the number of keys in that request.
    pub async fn delete_keys<I, K, P, Fut>(
        &self,
        bucket: String,
        keys: I,
        progress: P,
    ) -> Result<(), Error>
    where
        I: IntoIterator<Item = K>,
        K: Into<DeleteKey>,
        P: Fn(RequestReport) -> Fut,
        Fut: Future<Output = ()>,
    {
        let mut seen = std::collections::HashSet::new();
        let objects = keys
            .into_iter()
            .map(Into::into)
            .filter(|k: &DeleteKey| seen.insert(k.key.clone()))
            .map(DeleteKey::into_identifier)
            .collect::<Vec<_>>();
        let timeout = Arc::new(Mutex::new(TimeoutState::new(
            self.config.algorithm.clone(),
            self.config.delete_requests.clone(),
        )));
        let batches = objects
            .chunks(1000)
            .map(<[_]>::to_vec)
            .map(|batch| {
                delete_batch(
                    self.s3.clone(),
                    bucket.clone(),
                    batch,
                    self.config.algorithm.clone(),
                    timeout.clone(),
                    self.throttle.clone(),
                )
            })
            .collect::<Vec<_>>();
        stream::iter(batches)
            .buffer_unordered(self.config.delete_parallelization)
            .try_for_each(|report| progress(report).map(Ok))
            .await
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::test::rand_string;
    use rand::Rng;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[tokio::test]
    async fn test_s3_delete_files_progress() {
        // Minio does paging at 10'000 fles, so we need more than that.
        // It means this test will take a minutes or two.
        let algo = S3Algo::new(testing_sdk_client().await);
        let dir = rand_string(14);
        let dir2 = dir.clone();
        const N_FILES: usize = 11_000;
        let files = (0..N_FILES).map(move |i| ObjectSource::Data {
            data: vec![1, 2, 3],
            key: format!("{}/{}.file", dir2, i),
        });
        algo.upload_files(
            "test-bucket".into(),
            files,
            |result| async move {
                if result.seq % 100 == 0 {
                    println!("{} files uploaded", result.seq);
                }
            },
            |client| client.put_object(),
        )
        .await
        .unwrap();

        let listed_files = Arc::new(AtomicUsize::new(0));
        let deleted_files = Arc::new(AtomicUsize::new(0));
        let listed_files2 = listed_files.clone();
        let deleted_files2 = deleted_files.clone();

        // Do one listing only to check the exact file names
        let present = Arc::new(Mutex::new(std::collections::HashSet::new()));
        algo.list_prefix("test-bucket".into(), Some(dir.clone()))
            .process(|object| async {
                let name = object.key.unwrap_or_else(|| "NONE".to_string());
                println!("OBJ {}", name);
                present.lock().await.insert(name);
            })
            .await
            .unwrap();
        let mut present = present.lock().await;

        // All files are present
        for i in 0..N_FILES {
            let file_name = &format!("{}/{}.file", dir, i);
            assert!(present.remove(file_name));
        }

        // No unexpected filesnames.
        // Because once, it listed 11_200 files instead of 11_000
        if !present.is_empty() {
            println!("Left-over object names: {:?}", present);
            panic!("Not empty ({} files)", present.len());
        }

        // Assert that number of files is N_FILES
        let count = algo
            .list_prefix("test-bucket".into(), Some(dir.clone()))
            .flatten()
            .try_fold(0usize, |acc, _| ok(acc + 1))
            .await
            .unwrap();
        assert_eq!(count, N_FILES);

        // Delete all
        algo.list_prefix("test-bucket".into(), Some(dir.clone()))
            .delete_all(
                move |n| {
                    println!("Listed {} items", n);
                    let listed_files = listed_files2.clone();
                    async move {
                        listed_files.fetch_add(n, Ordering::Relaxed);
                    }
                },
                move |del_rep| {
                    let n = del_rep.size as usize;
                    println!("Deleted {} items", n);
                    let deleted_files = deleted_files2.clone();
                    async move {
                        deleted_files.fetch_add(n, Ordering::Relaxed);
                    }
                },
            )
            .await
            .unwrap();

        // Assert number of objects listed and deleted
        assert_eq!(listed_files.load(Ordering::Relaxed), N_FILES);
        assert_eq!(deleted_files.load(Ordering::Relaxed), N_FILES);

        // Assert that number of files is 0
        let count = algo
            .list_prefix("test-bucket".into(), Some(dir))
            .flatten()
            .try_fold(0usize, |acc, _| ok(acc + 1))
            .await
            .unwrap();

        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn test_s3_download_files() {
        let algo = S3Algo::new(testing_sdk_client().await);
        let dir = rand_string(14);
        let dir2 = dir.clone();

        // Test with a reasonable number of files to verify concurrency
        const N_FILES: usize = 50;
        const FILE_DATA: &[u8] = b"test data content for download";

        // Upload test files
        let files = (0..N_FILES).map(move |i| ObjectSource::Data {
            data: FILE_DATA.to_vec(),
            key: format!("{}/{}.file", dir2, i),
        });
        algo.upload_files(
            "test-bucket".into(),
            files,
            |_result| async move {},
            |client| client.put_object(),
        )
        .await
        .unwrap();

        // Download all files
        let downloaded_files = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let downloaded_files2 = downloaded_files.clone();

        algo.list_prefix("test-bucket".into(), Some(dir.clone()))
            .filter_keys(|key| !key.ends_with("archive.zip"))
            .download_all_stream()
            .try_for_each(|(key, body, size)| {
                let downloaded_files = downloaded_files2.clone();
                async move {
                    let mut contents = vec![];
                    tokio::io::copy(&mut body.into_async_read(), &mut contents)
                        .await
                        .unwrap();
                    downloaded_files.lock().await.insert(key, (contents, size));
                    Ok(())
                }
            })
            .await
            .unwrap();

        let downloaded = downloaded_files.lock().await;

        // Verify all files were downloaded
        assert_eq!(downloaded.len(), N_FILES);

        // Verify each file's content and size
        for i in 0..N_FILES {
            let key = format!("{}/{}.file", dir, i);
            let (contents, size) = downloaded
                .get(&key)
                .unwrap_or_else(|| panic!("File {} not found in downloaded files", key));
            assert_eq!(contents.as_slice(), FILE_DATA);
            assert_eq!(*size, Some(FILE_DATA.len() as i64));
        }

        // Cleanup: delete test files
        algo.list_prefix("test-bucket".into(), Some(dir))
            .delete_all(|_| async {}, |_| async {})
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_download_parallelism() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let algo = S3Algo::new(testing_sdk_client().await);
        let dir = rand_string(14);
        let dir2 = dir.clone();

        // Setup: 50 files, parallelism of 20, 100ms simulated delay each
        // Expected: ceil(50/20) = 3 batches
        // With real time: should take roughly 300ms + overhead
        const N_FILES: usize = 50;
        const PARALLELISM: usize = 20;
        const DELAY_PER_FILE: Duration = Duration::from_millis(100);
        const FILE_DATA: &[u8] = b"test data";

        // Upload test files (with real time)
        let files = (0..N_FILES).map(move |i| ObjectSource::Data {
            data: FILE_DATA.to_vec(),
            key: format!("{}/{}.file", dir2, i),
        });
        algo.upload_files(
            "test-bucket".into(),
            files,
            |_result| async move {},
            |client| client.put_object(),
        )
        .await
        .unwrap();

        // Track concurrency
        let current_concurrent = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let total_downloads = Arc::new(AtomicUsize::new(0));
        let sum_concurrent = Arc::new(AtomicUsize::new(0));

        let current_concurrent2 = current_concurrent.clone();
        let max_concurrent2 = max_concurrent.clone();
        let total_downloads2 = total_downloads.clone();
        let sum_concurrent2 = sum_concurrent.clone();

        let start = tokio::time::Instant::now();

        // Download with instrumentation
        let mut config = Config::default();
        config.download_parallelization = PARALLELISM;
        let algo_custom = S3Algo::with_config(testing_sdk_client().await, config);

        // Create hook that tracks concurrency and adds delay
        let hook = move || {
            let current = current_concurrent2.clone();
            let max = max_concurrent2.clone();
            let total = total_downloads2.clone();
            let sum = sum_concurrent2.clone();

            async move {
                // Increment current concurrent downloads
                let concurrent = current.fetch_add(1, Ordering::SeqCst) + 1;

                // Update max concurrent if needed
                max.fetch_max(concurrent, Ordering::SeqCst);

                // Track for mean calculation
                total.fetch_add(1, Ordering::SeqCst);
                sum.fetch_add(concurrent, Ordering::SeqCst);

                // Simulate variable network delay. A constant delay makes every batch of
                // `buffer_unordered` tasks finish in lockstep, draining the pipeline to zero
                // between synchronized waves. The resulting concurrency sawtooths 1..PARALLELISM
                // each wave, so its mean is only ~50% of the max — right on top of the assertion
                // threshold below, making it flaky. Jittering the delay desynchronizes
                // completions so the pipeline stays saturated near `PARALLELISM`.
                let jitter = Duration::from_millis(rand::rng().random_range(0..=80));
                tokio::time::sleep(DELAY_PER_FILE + jitter).await;

                // Decrement will happen after the download completes
                current.fetch_sub(1, Ordering::SeqCst);
            }
        };

        algo_custom
            .list_prefix("test-bucket".into(), Some(dir.clone()))
            .download_all_stream_internal(Some(hook))
            .try_for_each(|(_key, body, _size)| {
                async move {
                    // Read the body
                    let mut contents = vec![];
                    tokio::io::copy(&mut body.into_async_read(), &mut contents)
                        .await
                        .unwrap();
                    Ok(())
                }
            })
            .await
            .unwrap();

        let elapsed = start.elapsed();

        let max_concurrent_observed = max_concurrent.load(Ordering::SeqCst);
        let total = total_downloads.load(Ordering::SeqCst);
        let sum = sum_concurrent.load(Ordering::SeqCst);
        let mean_concurrent = sum as f64 / total as f64;

        // Cleanup
        algo.list_prefix("test-bucket".into(), Some(dir))
            .delete_all(|_| async {}, |_| async {})
            .await
            .unwrap();

        // Assertions
        println!("Elapsed: {:?}", elapsed);
        println!("Max concurrent: {}", max_concurrent_observed);
        println!("Mean concurrent: {:.2}", mean_concurrent);
        println!("Total downloads: {}", total);

        // Verify we downloaded all files
        assert_eq!(total, N_FILES, "Should download all {} files", N_FILES);

        // Verify parallelism
        assert_eq!(
            max_concurrent_observed, PARALLELISM,
            "Max concurrent downloads should equal parallelism setting of {}",
            PARALLELISM
        );

        // Mean concurrency should be reasonably high (at least 50% of max)
        // Lower bound accounts for startup/rampup effects
        println!(
            "Mean concurrency percentage: {}",
            mean_concurrent / (PARALLELISM as f64)
        );
        assert!(
            mean_concurrent >= PARALLELISM as f64 * 0.5,
            "Mean concurrent ({:.2}) should be at least 50% of max parallelism ({})",
            mean_concurrent,
            PARALLELISM
        );

        // Time check: with 2-3 batches of DELAY_PER_FILE each, should be roughly that much
        // Allow generous bounds due to S3 operation overhead
        let min_expected = DELAY_PER_FILE * ((N_FILES / PARALLELISM) as u32);
        let max_expected = min_expected * 10; // Allow 10x for S3 overhead + delays

        assert!(
            elapsed >= min_expected,
            "Elapsed time ({:?}) should be at least {} batches * {:?} = {:?}",
            elapsed,
            N_FILES / PARALLELISM,
            DELAY_PER_FILE,
            min_expected
        );
        assert!(elapsed <= max_expected,
                "Elapsed time ({:?}) should not exceed {:?} (10x theoretical minimum for test environment)",
                elapsed, max_expected);
    }
}
