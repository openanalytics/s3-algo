use crate::*;
use rand::Rng;
use std::path::Path;
use std::sync::Arc;
use timeout::TimeoutState;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;

/*
/// Timeout implementation used for testing
struct TimeoutState;
impl Timeout for TimeoutState {
    fn get_timeout(&self, _bytes: usize, _attempts: usize) -> Duration {
        Duration::from_secs(4)
    }
    fn update(&mut self, _: &RequestReport) {}
    fn get_estimate(&self) -> f64 {
        0.0
    }
}
*/

pub(crate) fn rand_string(n: usize) -> String {
    rand::rng()
        .sample_iter(&rand::distr::Alphanumeric)
        .take(n)
        .map(|x| x as char)
        .collect::<String>()
}

#[test]
fn everything_is_sync_and_static() {
    // This is only to test that it compiles
    fn verify<F, T>(_: F)
    where
        F: Future<Output = T> + Send + 'static,
    {
    }

    verify(s3_request(
        || async move { Ok((async move { Ok(()) }, 0)) },
        |_, size| size,
        AlgorithmConfig::default(),
        Arc::new(Mutex::new(TimeoutState::new(
            AlgorithmConfig::default(),
            SpecificTimings::default_for_bytes(),
        ))),
        Default::default(),
    ))
}

#[tokio::test]
async fn test_s3_upload_files() {
    const N_FILES: usize = 100;
    let tmp_dir = tempfile::Builder::new()
        .prefix("s3-testing")
        .tempdir()
        .unwrap();

    let s3 = testing_sdk_client().await;
    let algo = S3Algo::new(s3.clone());
    let dir_key = upload_test_files(algo.clone(), tmp_dir.path(), N_FILES)
        .await
        .unwrap();

    // Check that all files are there
    for i in 0..N_FILES {
        // let key = format!("{}/img_{}.tif", dir_key, i);
        let key = dir_key.join(format!("img_{}.tif", i));

        let response = s3
            .get_object()
            .bucket("test-bucket".to_string())
            .key(key.to_str().unwrap().to_string())
            .send()
            .await
            .unwrap();

        let mut body = response.body.into_async_read();
        let mut content = Vec::new();
        body.read_to_end(&mut content).await.unwrap();
        let content = std::str::from_utf8(&content).unwrap();
        assert_eq!(content, "file contents");
    }
}

#[tokio::test]
async fn test_s3_timeouts() {
    // TODO finish test
    // Currently just prints things to inspect how timeout behaves

    let bytes: Vec<usize> = vec![500_000, 999_999, 1_000_001, 2_000_000];
    // Test that timeout on successive errors follows a desired curve

    // These are all parameters related to timeout, shown explicitly
    let cfg = Config {
        algorithm: AlgorithmConfig {
            backoff: 1.5,
            base_timeout: 0.5,
            timeout_fraction: 1.5,
            avg_power: 0.7,
            ..Default::default()
        },
        ..Default::default()
    };

    for bytes in bytes {
        println!("# Bytes = {}", bytes);
        let timeout = TimeoutState::new(cfg.algorithm.clone(), cfg.put_requests.clone());

        let timeouts = (1..=10)
            .map(|retries| timeout.get_timeout(bytes, retries))
            .collect::<Vec<_>>();
        println!("{:?}", timeouts);
    }
}

/// Returns the common prefix of all files in S3
async fn upload_test_files(s3: S3Algo, parent: &Path, n_files: usize) -> Result<PathBuf, Error> {
    let dir_key = Path::new(&rand_string(4))
        .join(rand_string(4))
        .join(rand_string(4));
    let dir = parent.join(&dir_key);
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..n_files {
        std::fs::write(dir.join(format!("img_{}.tif", i)), "file contents").unwrap();
    }

    println!("Upload {} to {:?} ", dir.display(), dir_key);
    s3.upload_files(
        "test-bucket".into(),
        files_recursive(dir.clone(), dir.strip_prefix(parent).unwrap().to_owned()),
        |_| async move {},
        |client| client.put_object(),
    )
    .await?;
    Ok(dir_key)
}

async fn get_object_contents(s3: &Client, bucket: &str, key: &str) -> Result<Vec<u8>, Error> {
    let response = s3.get_object().bucket(bucket).key(key).send().await?;
    let mut content = Vec::new();
    response
        .body
        .into_async_read()
        .read_to_end(&mut content)
        .await
        .unwrap();
    Ok(content)
}

/// Keys that need URL-encoding in the `x-amz-copy-source` header
const SPECIAL_KEYS: &[&str] = &[
    "with space.txt",
    "plus+sign.txt",
    "unicode-æøå.txt",
    "a%20b?c#d.txt",
];

async fn upload_special_files(algo: &S3Algo, prefix: &str) {
    let files = SPECIAL_KEYS.iter().map({
        let prefix = prefix.to_owned();
        move |name| ObjectSource::data(name.as_bytes().to_vec(), format!("{}/{}", prefix, name))
    });
    algo.upload_files(
        "test-bucket".into(),
        files.collect::<Vec<_>>().into_iter(),
        |_| async move {},
        |client| client.put_object(),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_move_files() {
    const N_FILES: usize = 100;
    let s3 = testing_sdk_client().await;
    let algo = S3Algo::new(s3.clone());
    let tmp_dir = tempfile::Builder::new()
        .prefix("s3-testing")
        .tempdir()
        .unwrap();
    let prefix = upload_test_files(algo.clone(), tmp_dir.path(), N_FILES)
        .await
        .unwrap();
    let prefix = prefix.to_str().unwrap().to_owned();
    upload_special_files(&algo, &prefix).await;
    let new_prefix = format!("test_move_files/{}", rand_string(8));
    println!("Move prefix {} to {}", prefix, new_prefix);

    let n_moved = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n_moved2 = n_moved.clone();
    algo.list_prefix("test-bucket".into(), Some(prefix.clone()))
        .move_to_prefix(
            None,
            new_prefix.clone(),
            move |_| {
                n_moved2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                async {}
            },
            |client| client.copy_object(),
        )
        .await
        .unwrap();
    assert_eq!(
        n_moved.load(std::sync::atomic::Ordering::Relaxed),
        N_FILES + SPECIAL_KEYS.len()
    );

    // Check that all files are under `new_prefix` and not under `prefix`
    let names = (0..N_FILES)
        .map(|i| format!("img_{}.tif", i))
        .chain(SPECIAL_KEYS.iter().map(|x| x.to_string()));
    for name in names {
        get_object_contents(&s3, "test-bucket", &format!("{}/{}", new_prefix, name))
            .await
            .unwrap();
        get_object_contents(&s3, "test-bucket", &format!("{}/{}", prefix, name))
            .await
            .unwrap_err();
    }

    algo.list_prefix("test-bucket".into(), Some(new_prefix))
        .delete_all(|_| async {}, |_| async {})
        .await
        .unwrap();
}

#[tokio::test]
async fn test_copy_files() {
    const N_FILES: usize = 100;
    let s3 = testing_sdk_client().await;
    let algo = S3Algo::new(s3.clone());
    let tmp_dir = tempfile::Builder::new()
        .prefix("s3-testing")
        .tempdir()
        .unwrap();
    let prefix = upload_test_files(algo.clone(), tmp_dir.path(), N_FILES)
        .await
        .unwrap();
    let prefix = prefix.to_str().unwrap().to_owned();
    upload_special_files(&algo, &prefix).await;
    let n_total = N_FILES + SPECIAL_KEYS.len();

    let n_mapped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n_mapped2 = n_mapped.clone();
    let reports = Arc::new(Mutex::new(Vec::new()));
    let reports2 = reports.clone();
    algo.list_prefix("test-bucket".into(), Some(prefix.clone()))
        .copy_all(
            Some("test-bucket2".into()),
            move |key| {
                n_mapped2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                format!("test_copy_files/{}", key)
            },
            move |report| {
                let reports = reports2.clone();
                async move { reports.lock().await.push(report) }
            },
            |client| client.copy_object(),
        )
        .await
        .unwrap();
    assert_eq!(n_mapped.load(std::sync::atomic::Ordering::Relaxed), n_total);

    // Progress was reported once per object, with sequence numbers 0..n and sizes in bytes
    let reports = reports.lock().await;
    assert_eq!(reports.len(), n_total);
    let mut seqs = reports.iter().map(|r| r.seq).collect::<Vec<_>>();
    seqs.sort_unstable();
    assert_eq!(seqs, (0..n_total).collect::<Vec<_>>());
    let total_bytes: usize = reports.iter().map(|r| r.size).sum();
    let expected_bytes =
        N_FILES * "file contents".len() + SPECIAL_KEYS.iter().map(|x| x.len()).sum::<usize>();
    assert_eq!(total_bytes, expected_bytes);

    // Check that all objects are present in both buckets, with the right contents
    let expected = (0..N_FILES)
        .map(|i| (format!("img_{}.tif", i), b"file contents".to_vec()))
        .chain(
            SPECIAL_KEYS
                .iter()
                .map(|x| (x.to_string(), x.as_bytes().to_vec())),
        );
    for (name, contents) in expected {
        let key = format!("{}/{}", prefix, name);
        let copied = get_object_contents(&s3, "test-bucket2", &format!("test_copy_files/{}", key))
            .await
            .unwrap();
        assert_eq!(copied, contents);
        let original = get_object_contents(&s3, "test-bucket", &key).await.unwrap();
        assert_eq!(original, contents);
    }

    for (bucket, prefix) in [
        ("test-bucket", prefix.clone()),
        ("test-bucket2", format!("test_copy_files/{}", prefix)),
    ] {
        algo.list_prefix(bucket.into(), Some(prefix))
            .delete_all(|_| async {}, |_| async {})
            .await
            .unwrap();
    }
}

/// Requests received by `fake_s3`: (method, path and query, body)
type Requests = Arc<std::sync::Mutex<Vec<(String, String, String)>>>;

#[tokio::test]
async fn test_two_phase_move() {
    const N_FILES: usize = 30;
    let s3 = testing_sdk_client().await;
    let algo = S3Algo::new(s3.clone());
    let tmp_dir = tempfile::Builder::new()
        .prefix("s3-testing")
        .tempdir()
        .unwrap();
    let prefix = upload_test_files(algo.clone(), tmp_dir.path(), N_FILES)
        .await
        .unwrap();
    let prefix = prefix.to_str().unwrap().to_owned();
    upload_special_files(&algo, &prefix).await;
    let n_total = N_FILES + SPECIAL_KEYS.len();
    let expected_bytes =
        N_FILES * "file contents".len() + SPECIAL_KEYS.iter().map(|x| x.len()).sum::<usize>();

    // Several pages
    let n_pages = algo
        .list_prefix_paged("test-bucket".into(), Some(prefix.clone()), Some(7))
        .try_fold(0, |n, _| async move { Ok(n + 1) })
        .await
        .unwrap();
    assert!(n_pages > 1);
    let listed = algo
        .list_prefix_paged("test-bucket".into(), Some(prefix.clone()), Some(7))
        .collect()
        .await
        .unwrap();
    assert_eq!(listed.bucket, "test-bucket");
    assert_eq!(listed.prefix, prefix);
    assert_eq!(listed.objects.len(), n_total);
    assert_eq!(listed.total_size(), expected_bytes as u64);
    assert!(listed.objects.iter().all(|o| o.e_tag.is_some()));

    // Uploaded after the listing: must be neither copied nor deleted
    let late_key = format!("{}/late.txt", prefix);
    s3.put_object()
        .bucket("test-bucket")
        .key(&late_key)
        .body(b"late".to_vec().into())
        .send()
        .await
        .unwrap();

    let progressed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let progressed2 = progressed.clone();
    let dest_prefix = format!("test_two_phase_move/{}", rand_string(8));
    let dest_prefix2 = dest_prefix.clone();
    let copied = algo
        .copy_listed(
            &listed,
            Some("test-bucket2".into()),
            move |key| format!("{}/{}", dest_prefix2, key),
            move |copied| {
                progressed2.lock().unwrap().push(copied.src_key);
                async {}
            },
            |client| client.copy_object(),
        )
        .await
        .unwrap();

    let mut listed_keys = listed
        .objects
        .iter()
        .map(|o| o.key.clone())
        .collect::<Vec<_>>();
    listed_keys.sort();
    let mut copied_keys = copied.iter().map(|c| c.src_key.clone()).collect::<Vec<_>>();
    copied_keys.sort();
    assert_eq!(copied_keys, listed_keys);
    let mut progressed = progressed.lock().unwrap().clone();
    progressed.sort();
    assert_eq!(progressed, listed_keys);
    for c in &copied {
        let listed = listed.objects.iter().find(|o| o.key == c.src_key).unwrap();
        assert_eq!(c.dest_key, format!("{}/{}", dest_prefix, c.src_key));
        assert_eq!(c.size, listed.size);
        assert_eq!(c.src_e_tag, listed.e_tag);
    }
    get_object_contents(
        &s3,
        "test-bucket2",
        &format!("{}/{}", dest_prefix, late_key),
    )
    .await
    .unwrap_err();

    let n_deleted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n_deleted2 = n_deleted.clone();
    algo.delete_keys("test-bucket".into(), &copied, move |report| {
        n_deleted2.fetch_add(report.size, std::sync::atomic::Ordering::SeqCst);
        async {}
    })
    .await
    .unwrap();
    assert_eq!(n_deleted.load(std::sync::atomic::Ordering::SeqCst), n_total);

    // Only the late object remains at the source, and everything is at the destination
    let remaining = algo
        .list_prefix("test-bucket".into(), Some(prefix.clone()))
        .collect()
        .await
        .unwrap();
    assert_eq!(
        remaining
            .objects
            .iter()
            .map(|o| o.key.as_str())
            .collect::<Vec<_>>(),
        vec![late_key.as_str()]
    );
    for c in &copied {
        get_object_contents(&s3, "test-bucket2", &c.dest_key)
            .await
            .unwrap();
    }

    for (bucket, prefix) in [("test-bucket", prefix), ("test-bucket2", dest_prefix)] {
        algo.list_prefix(bucket.into(), Some(prefix))
            .delete_all(|_| async {}, |_| async {})
            .await
            .unwrap();
    }
}

/// An object overwritten after listing is not copied (the copy is conditional on the ETag).
#[tokio::test]
async fn test_copy_listed_requires_listed_version() {
    let s3 = testing_sdk_client().await;
    let algo = S3Algo::new(s3.clone());
    let prefix = format!(
        "test_copy_listed_requires_listed_version/{}",
        rand_string(8)
    );
    for key in ["a", "b"] {
        s3.put_object()
            .bucket("test-bucket")
            .key(format!("{}/{}", prefix, key))
            .body(b"original".to_vec().into())
            .send()
            .await
            .unwrap();
    }
    let listed = algo
        .list_prefix("test-bucket".into(), Some(prefix.clone()))
        .collect()
        .await
        .unwrap();
    s3.put_object()
        .bucket("test-bucket")
        .key(format!("{}/b", prefix))
        .body(b"modified".to_vec().into())
        .send()
        .await
        .unwrap();

    let progressed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let progressed2 = progressed.clone();
    let err = algo
        .copy_listed(
            &listed,
            Some("test-bucket2".into()),
            |key| key.to_owned(),
            move |copied| {
                progressed2.lock().unwrap().push(copied.src_key);
                async {}
            },
            |client| client.copy_object(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.class(), ErrorClass::Permanent);
    assert_eq!(*progressed.lock().unwrap(), vec![format!("{}/a", prefix)]);
    get_object_contents(&s3, "test-bucket2", &format!("{}/b", prefix))
        .await
        .unwrap_err();

    for bucket in ["test-bucket", "test-bucket2"] {
        algo.list_prefix(bucket.into(), Some(prefix.clone()))
            .delete_all(|_| async {}, |_| async {})
            .await
            .unwrap();
    }
}

fn listed_objects(keys: &[&str]) -> ListedObjects {
    ListedObjects {
        bucket: "bucket".into(),
        prefix: String::new(),
        objects: keys
            .iter()
            .map(|key| ListedObject {
                key: key.to_string(),
                size: 1,
                e_tag: Some(format!("\"etag-{}\"", key)),
                storage_class: None,
            })
            .collect(),
    }
}

const COPY_RESULT: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CopyObjectResult><ETag>\"x\"</ETag></CopyObjectResult>";
const DELETE_RESULT: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"></DeleteResult>";

#[tokio::test]
async fn test_identity_mapping_and_empty_input_make_no_requests() {
    let (s3, requests) = fake_s3(|_, _, _, _| (500, s3_error("InternalError"))).await;
    let algo = S3Algo::with_config(s3, fast_config());
    let listed = listed_objects(&["a", "b"]);

    fn verify_send<T: Send>(t: T) -> T {
        t
    }
    let copied = verify_send(algo.copy_listed(
        &listed,
        None,
        |key| key.to_owned(),
        |_| async {},
        |client| client.copy_object(),
    ))
    .await
    .unwrap();
    assert!(copied.is_empty());
    verify_send(algo.delete_keys("bucket".into(), &copied, |_| async {}))
        .await
        .unwrap();
    let copied = verify_send(algo.stream_copy_listed(
        &algo,
        &listed,
        "bucket".into(),
        |key| key.to_owned(),
        |_| async {},
        |client| client.put_object(),
    ))
    .await
    .unwrap();
    assert!(copied.is_empty());
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn test_copy_listed_stops_on_first_error() {
    let handler = |method: &str, path: &str, _: &str, _| {
        assert_eq!(method, "PUT");
        if path.split('?').next().unwrap().ends_with("/bad") {
            (403, s3_error("AccessDenied"))
        } else {
            (200, COPY_RESULT.to_string())
        }
    };

    // Sequential: nothing after the failing object is copied
    let (s3, requests) = fake_s3(handler).await;
    let config = Config {
        copy_parallelization: 1,
        ..fast_config()
    };
    let algo = S3Algo::with_config(s3, config);
    let n_progress = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n_progress2 = n_progress.clone();
    let err = algo
        .copy_listed(
            &listed_objects(&["bad", "a", "b"]),
            Some("dest".into()),
            |key| key.to_owned(),
            move |_| {
                n_progress2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {}
            },
            |client| client.copy_object(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.class(), ErrorClass::Permanent);
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(n_progress.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Concurrent: copies in flight when the error occurs are completed and reported
    let (s3, requests) = fake_s3(handler).await;
    let algo = S3Algo::with_config(s3, fast_config());
    let progressed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let progressed2 = progressed.clone();
    algo.copy_listed(
        &listed_objects(&["a", "bad", "b"]),
        Some("dest".into()),
        |key| key.to_owned(),
        move |copied| {
            progressed2.lock().unwrap().push(copied.src_key);
            async {}
        },
        |client| client.copy_object(),
    )
    .await
    .unwrap_err();
    assert_eq!(requests.lock().unwrap().len(), 3);
    let mut progressed = progressed.lock().unwrap().clone();
    progressed.sort();
    assert_eq!(progressed, vec!["a", "b"]);
}

#[tokio::test]
async fn test_stream_copy_listed() {
    const N_FILES: usize = 20;
    // Separate clients for source and destination
    let src = S3Algo::new(testing_sdk_client().await);
    let dest = S3Algo::new(testing_sdk_client().await);
    let s3 = testing_sdk_client().await;
    let tmp_dir = tempfile::Builder::new()
        .prefix("s3-testing")
        .tempdir()
        .unwrap();
    let prefix = upload_test_files(src.clone(), tmp_dir.path(), N_FILES)
        .await
        .unwrap();
    let prefix = prefix.to_str().unwrap().to_owned();
    upload_special_files(&src, &prefix).await;
    s3.put_object()
        .bucket("test-bucket")
        .key(format!("{}/with-metadata.json", prefix))
        .body(b"{\"a\": 1}".to_vec().into())
        .content_type("application/json")
        .cache_control("max-age=60")
        .content_disposition("attachment")
        .metadata("origin", "test")
        .metadata("other", "value")
        .send()
        .await
        .unwrap();
    let n_total = N_FILES + SPECIAL_KEYS.len() + 1;

    let listed = src
        .list_prefix("test-bucket".into(), Some(prefix.clone()))
        .collect()
        .await
        .unwrap();
    assert_eq!(listed.objects.len(), n_total);

    let progressed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let progressed2 = progressed.clone();
    let dest_prefix = format!("test_stream_copy_listed/{}", rand_string(8));
    let mapping = {
        let (prefix, dest_prefix) = (prefix.clone(), dest_prefix.clone());
        move |key: &str| key.replacen(&prefix, &dest_prefix, 1)
    };
    let copied = dest
        .stream_copy_listed(
            &src,
            &listed,
            "test-bucket2".into(),
            mapping.clone(),
            move |copied| {
                progressed2.lock().unwrap().push(copied.src_key);
                async {}
            },
            |client| client.put_object(),
        )
        .await
        .unwrap();

    let mut listed_keys = listed
        .objects
        .iter()
        .map(|o| o.key.clone())
        .collect::<Vec<_>>();
    listed_keys.sort();
    let mut copied_keys = copied.iter().map(|c| c.src_key.clone()).collect::<Vec<_>>();
    copied_keys.sort();
    assert_eq!(copied_keys, listed_keys);
    let mut progressed = progressed.lock().unwrap().clone();
    progressed.sort();
    assert_eq!(progressed, listed_keys);
    let mut seqs = copied.iter().map(|c| c.report.seq).collect::<Vec<_>>();
    seqs.sort_unstable();
    assert_eq!(seqs, (0..n_total).collect::<Vec<_>>());

    for c in &copied {
        let listed = listed.objects.iter().find(|o| o.key == c.src_key).unwrap();
        assert_eq!(c.dest_key, mapping(&c.src_key));
        assert_eq!(c.size, listed.size);
        assert_eq!(c.report.size as u64, listed.size);
        assert_eq!(c.src_e_tag, listed.e_tag);
        assert_eq!(
            get_object_contents(&s3, "test-bucket2", &c.dest_key)
                .await
                .unwrap(),
            get_object_contents(&s3, "test-bucket", &c.src_key)
                .await
                .unwrap()
        );
        let head =
            |bucket: &'static str, key: String| s3.head_object().bucket(bucket).key(key).send();
        let (s, d) = (
            head("test-bucket", c.src_key.clone()).await.unwrap(),
            head("test-bucket2", c.dest_key.clone()).await.unwrap(),
        );
        assert_eq!(d.content_length, s.content_length);
        assert_eq!(d.content_type, s.content_type);
        assert_eq!(d.cache_control, s.cache_control);
        assert_eq!(d.content_disposition, s.content_disposition);
        assert_eq!(d.metadata, s.metadata);
        if c.src_key.ends_with("with-metadata.json") {
            assert_eq!(d.content_type.as_deref(), Some("application/json"));
            assert_eq!(d.cache_control.as_deref(), Some("max-age=60"));
            let metadata = d.metadata.unwrap();
            assert_eq!(metadata.get("origin").map(String::as_str), Some("test"));
            assert_eq!(metadata.get("other").map(String::as_str), Some("value"));
        }
    }

    for (bucket, prefix) in [("test-bucket", prefix), ("test-bucket2", dest_prefix)] {
        src.list_prefix(bucket.into(), Some(prefix))
            .delete_all(|_| async {}, |_| async {})
            .await
            .unwrap();
    }
}

/// An object overwritten after listing is not copied (the GET is conditional on the ETag).
#[tokio::test]
async fn test_stream_copy_listed_requires_listed_version() {
    let s3 = testing_sdk_client().await;
    let src = S3Algo::new(s3.clone());
    let dest = S3Algo::new(testing_sdk_client().await);
    let prefix = format!(
        "test_stream_copy_listed_requires_listed_version/{}",
        rand_string(8)
    );
    for key in ["a", "b"] {
        s3.put_object()
            .bucket("test-bucket")
            .key(format!("{}/{}", prefix, key))
            .body(b"original".to_vec().into())
            .send()
            .await
            .unwrap();
    }
    let listed = src
        .list_prefix("test-bucket".into(), Some(prefix.clone()))
        .collect()
        .await
        .unwrap();
    s3.put_object()
        .bucket("test-bucket")
        .key(format!("{}/b", prefix))
        .body(b"modified".to_vec().into())
        .send()
        .await
        .unwrap();

    let progressed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let progressed2 = progressed.clone();
    let err = dest
        .stream_copy_listed(
            &src,
            &listed,
            "test-bucket2".into(),
            |key| key.to_owned(),
            move |copied| {
                progressed2.lock().unwrap().push(copied.src_key);
                async {}
            },
            |client| client.put_object(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.class(), ErrorClass::Permanent, "{}", err);
    assert_eq!(*progressed.lock().unwrap(), vec![format!("{}/a", prefix)]);
    get_object_contents(&s3, "test-bucket2", &format!("{}/b", prefix))
        .await
        .unwrap_err();

    for bucket in ["test-bucket", "test-bucket2"] {
        src.list_prefix(bucket.into(), Some(prefix.clone()))
            .delete_all(|_| async {}, |_| async {})
            .await
            .unwrap();
    }
}

/// A failed PUT is retried by redoing the GET, as the streamed body can't be replayed.
#[tokio::test]
async fn test_stream_copy_retry_redoes_get() {
    let (src_s3, src_requests) = fake_s3(|method, path, _, _| {
        assert_eq!(method, "GET");
        assert!(path.starts_with("/bucket/a"), "{}", path);
        (200, "x".to_string())
    })
    .await;
    let (dest_s3, dest_requests) = fake_s3(|method, path, _, n| {
        assert_eq!(method, "PUT");
        assert!(path.starts_with("/dest/a"), "{}", path);
        if n == 0 {
            (500, s3_error("InternalError"))
        } else {
            (200, String::new())
        }
    })
    .await;
    let src = S3Algo::with_config(src_s3, fast_config());
    let dest = S3Algo::with_config(dest_s3, fast_config());
    let copied = dest
        .stream_copy_listed(
            &src,
            &listed_objects(&["a"]),
            "dest".into(),
            |key| key.to_owned(),
            |_| async {},
            |client| client.put_object(),
        )
        .await
        .unwrap();
    assert_eq!(copied.len(), 1);
    assert_eq!(copied[0].report.attempts, 2);
    assert_eq!(src_requests.lock().unwrap().len(), 2);
    let dest_requests = dest_requests.lock().unwrap();
    assert_eq!(dest_requests.len(), 2);
    // The body is `aws-chunked` encoded, with a trailing checksum
    assert!(
        dest_requests
            .iter()
            .all(|(_, _, body)| body.contains("\r\nx\r\n")),
        "{:?}",
        dest_requests
    );
}

#[tokio::test]
async fn test_stream_copy_listed_stops_on_first_error() {
    let get = |method: &str, path: &str, _: &str, _| {
        assert_eq!(method, "GET");
        if path.split('?').next().unwrap().ends_with("/bad") {
            (403, s3_error("AccessDenied"))
        } else {
            (200, "x".to_string())
        }
    };
    let put = |method: &str, _: &str, _: &str, _| {
        assert_eq!(method, "PUT");
        (200, String::new())
    };

    // Sequential: nothing after the failing object is copied
    let (src_s3, src_requests) = fake_s3(get).await;
    let (dest_s3, dest_requests) = fake_s3(put).await;
    let src = S3Algo::with_config(src_s3, fast_config());
    let config = Config {
        copy_parallelization: 1,
        ..fast_config()
    };
    let dest = S3Algo::with_config(dest_s3, config);
    let n_progress = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n_progress2 = n_progress.clone();
    let err = dest
        .stream_copy_listed(
            &src,
            &listed_objects(&["bad", "a", "b"]),
            "dest".into(),
            |key| key.to_owned(),
            move |_| {
                n_progress2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {}
            },
            |client| client.put_object(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.class(), ErrorClass::Permanent);
    assert_eq!(src_requests.lock().unwrap().len(), 1);
    assert_eq!(dest_requests.lock().unwrap().len(), 0);
    assert_eq!(n_progress.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Concurrent: copies in flight when the error occurs are completed and reported
    let (src_s3, src_requests) = fake_s3(get).await;
    let (dest_s3, dest_requests) = fake_s3(put).await;
    let src = S3Algo::with_config(src_s3, fast_config());
    let dest = S3Algo::with_config(dest_s3, fast_config());
    let progressed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let progressed2 = progressed.clone();
    dest.stream_copy_listed(
        &src,
        &listed_objects(&["a", "bad", "b"]),
        "dest".into(),
        |key| key.to_owned(),
        move |copied| {
            progressed2.lock().unwrap().push(copied.src_key);
            async {}
        },
        |client| client.put_object(),
    )
    .await
    .unwrap_err();
    assert_eq!(src_requests.lock().unwrap().len(), 3);
    assert_eq!(dest_requests.lock().unwrap().len(), 2);
    let mut progressed = progressed.lock().unwrap().clone();
    progressed.sort();
    assert_eq!(progressed, vec!["a", "b"]);
}

#[tokio::test]
async fn test_delete_keys_batches_and_retries() {
    let slowed_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (s3, requests) = fake_s3(move |method, path, body, _| {
        assert_eq!(method, "POST");
        assert!(path.starts_with("/bucket") && path.contains("delete"), "{}", path);
        if body.contains("<Key>k1500</Key>")
            && !slowed_down.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            (200, "<?xml version=\"1.0\" encoding=\"UTF-8\"?><DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Error><Key>k1500</Key><Code>SlowDown</Code><Message>m</Message></Error></DeleteResult>".to_string())
        } else {
            (200, DELETE_RESULT.to_string())
        }
    })
    .await;
    let algo = S3Algo::with_config(s3, fast_config());
    let keys = (0..2500)
        .map(|i| format!("k{}", i))
        .chain(std::iter::once("k0".to_string()));
    let reports = Arc::new(std::sync::Mutex::new(Vec::new()));
    let reports2 = reports.clone();
    algo.delete_keys("bucket".into(), keys, move |report| {
        reports2.lock().unwrap().push(report);
        async {}
    })
    .await
    .unwrap();

    let bodies = requests
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, body)| body.clone())
        .collect::<Vec<_>>();
    // 3 batches + 1 retry of the failed key
    assert_eq!(bodies.len(), 4);
    let n_keys = |body: &str| body.matches("<Key>").count();
    let mut sizes = bodies.iter().map(|b| n_keys(b)).collect::<Vec<_>>();
    sizes.sort_unstable();
    assert_eq!(sizes, vec![1, 500, 1000, 1000]);
    assert!(bodies
        .iter()
        .any(|b| b.contains("<Key>k1500</Key>") && n_keys(b) == 1));
    // Unconditional delete
    assert!(!bodies[0].contains("<ETag>"));

    let reports = reports.lock().unwrap();
    assert_eq!(reports.len(), 3);
    assert_eq!(reports.iter().map(|r| r.size).sum::<usize>(), 2500);
}

#[tokio::test]
async fn test_delete_keys_conditional_on_etag() {
    let (s3, requests) = fake_s3(|_, _, _, _| (200, "<?xml version=\"1.0\" encoding=\"UTF-8\"?><DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Error><Key>b</Key><Code>PreconditionFailed</Code><Message>m</Message></Error></DeleteResult>".to_string())).await;
    let algo = S3Algo::with_config(s3, fast_config());
    let listed = listed_objects(&["a", "b"]);
    let err = algo
        .delete_keys("bucket".into(), &listed.objects, |_| async {})
        .await
        .unwrap_err();
    match err {
        Error::DeleteObjectsPartial { errors, class } => {
            assert_eq!(class, ErrorClass::Permanent);
            assert_eq!(errors[0].key.as_deref(), Some("b"));
            assert_eq!(errors[0].code.as_deref(), Some("PreconditionFailed"));
        }
        e => panic!("Unexpected error {}", e),
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body = &requests[0].2;
    assert!(
        body.contains("<Key>a</Key><ETag>&quot;etag-a&quot;</ETag>")
            || body.contains("<Key>a</Key><ETag>\"etag-a\"</ETag>"),
        "{}",
        body
    );
}

/// Minimal fake S3 HTTP server. `handler(method, path_and_query, body, n)` returns
/// (status, body), where `n` is the number of the request (starting at 0).
async fn fake_s3<H>(handler: H) -> (Client, Requests)
where
    H: Fn(&str, &str, &str, usize) -> (u16, String) + Send + Sync + 'static,
{
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests: Requests = Default::default();
    let requests2 = requests.clone();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (requests, handler) = (requests2.clone(), handler.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, header_end) = loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break (String::from_utf8_lossy(&buf[..i]).to_string(), i + 4);
                    }
                };
                let content_length = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .map(|(_, v)| v.trim().parse::<usize>().unwrap())
                    .unwrap_or(0);
                while buf.len() < header_end + content_length {
                    let n = socket.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
                let mut request_line = head.lines().next().unwrap().split(' ');
                let method = request_line.next().unwrap().to_string();
                let path = request_line.next().unwrap().to_string();
                let n = {
                    let mut requests = requests.lock().unwrap();
                    requests.push((method.clone(), path.clone(), body.clone()));
                    requests.len() - 1
                };
                let (status, response) = handler(&method, &path, &body, n);
                let response = format!(
                    "HTTP/1.1 {} X\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    response.len(),
                    response
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    // A client *with* SDK retries, to check that S3Algo disables them
    let config = aws_sdk_s3::config::Builder::new()
        .behavior_version(aws_config::BehaviorVersion::latest())
        .region(aws_sdk_s3::config::Region::new("eu-west-1"))
        .credentials_provider(aws_sdk_s3::config::Credentials::new(
            "a", "b", None, None, "test",
        ))
        .endpoint_url(format!("http://{}", addr))
        .force_path_style(true)
        .retry_config(aws_sdk_s3::config::retry::RetryConfig::standard().with_max_attempts(3))
        .build();
    (Client::from_conf(config), requests)
}

fn s3_error(code: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{}</Code><Message>m</Message><RequestId>r</RequestId></Error>",
        code
    )
}

/// Fast backoffs for testing
fn fast_config() -> Config {
    Config {
        algorithm: AlgorithmConfig {
            base_timeout: 5.0,
            retry_backoff: 0.01,
            throttle_backoff: 0.1,
            max_retry_backoff: 1.0,
            n_retries: 4,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn test_slowdown_is_retried_by_s3algo_with_backoff() {
    let (s3, requests) = fake_s3(|_, _, _, n| {
        if n < 2 {
            (503, s3_error("SlowDown"))
        } else {
            (200, String::new())
        }
    })
    .await;
    let algo = S3Algo::with_config(s3, fast_config());
    let reports = Arc::new(std::sync::Mutex::new(Vec::new()));
    let reports2 = reports.clone();
    let start = tokio::time::Instant::now();
    algo.upload_files(
        "bucket".into(),
        std::iter::once(ObjectSource::data("x", "key".into())),
        move |report| {
            reports2.lock().unwrap().push(report);
            async {}
        },
        |client| client.put_object(),
    )
    .await
    .unwrap();
    // 2x SlowDown, then success. All three attempts were made by S3Algo (not by the SDK)
    assert_eq!(requests.lock().unwrap().len(), 3);
    assert_eq!(reports.lock().unwrap()[0].attempts, 3);
    // Throttling backoff: [0.05, 0.1] + [0.1, 0.2] seconds
    assert!(start.elapsed() >= Duration::from_millis(150));
}

#[tokio::test]
async fn test_permanent_error_is_not_retried() {
    let (s3, requests) = fake_s3(|_, _, _, _| (403, s3_error("AccessDenied"))).await;
    let algo = S3Algo::with_config(s3, fast_config());
    let err = algo
        .upload_files(
            "bucket".into(),
            std::iter::once(ObjectSource::data("x", "key".into())),
            |_| async {},
            |client| client.put_object(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.class(), ErrorClass::Permanent);
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn test_slowdown_gives_up_after_n_retries() {
    let (s3, requests) = fake_s3(|_, _, _, _| (503, s3_error("SlowDown"))).await;
    let config = fast_config();
    let n_retries = config.algorithm.n_retries;
    let algo = S3Algo::with_config(s3, config);
    let err = algo
        .upload_files(
            "bucket".into(),
            std::iter::once(ObjectSource::data("x", "key".into())),
            |_| async {},
            |client| client.put_object(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.class(), ErrorClass::Throttling);
    assert_eq!(requests.lock().unwrap().len(), n_retries + 1);
}

#[tokio::test]
async fn test_delete_all_retries_only_failed_keys() {
    const LIST: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>bucket</Name><Prefix></Prefix><KeyCount>3</KeyCount><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated><Contents><Key>a</Key><Size>1</Size></Contents><Contents><Key>b</Key><Size>1</Size></Contents><Contents><Key>c</Key><Size>1</Size></Contents></ListBucketResult>";
    let n_deletes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n_deletes2 = n_deletes.clone();
    let (s3, requests) = fake_s3(move |method, _, _, _| {
        if method == "GET" {
            return (200, LIST.to_string());
        }
        // First DeleteObjects: S3 reports SlowDown for key `b` only
        if n_deletes2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            (200, "<?xml version=\"1.0\" encoding=\"UTF-8\"?><DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Error><Key>b</Key><Code>SlowDown</Code><Message>m</Message></Error></DeleteResult>".to_string())
        } else {
            (200, "<?xml version=\"1.0\" encoding=\"UTF-8\"?><DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"></DeleteResult>".to_string())
        }
    })
    .await;
    let algo = S3Algo::with_config(s3, fast_config());
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deleted2 = deleted.clone();
    algo.list_prefix("bucket".into(), None)
        .delete_all(
            |_| async {},
            move |report| {
                deleted2.lock().unwrap().push(report);
                async {}
            },
        )
        .await
        .unwrap();

    let deletes = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _, _)| method == "POST")
        .map(|(_, _, body)| body.clone())
        .collect::<Vec<_>>();
    assert_eq!(deletes.len(), 2);
    for key in ["a", "b", "c"] {
        assert!(deletes[0].contains(&format!("<Key>{}</Key>", key)));
    }
    // The retry only contains the failed key
    assert!(deletes[1].contains("<Key>b</Key>"));
    assert!(!deletes[1].contains("<Key>a</Key>"));
    assert!(!deletes[1].contains("<Key>c</Key>"));

    let deleted = deleted.lock().unwrap();
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0].size, 3);
    assert_eq!(deleted[0].attempts, 2);
}

#[tokio::test]
async fn test_delete_all_fails_on_permanent_key_error() {
    let (s3, _) = fake_s3(move |method, _, _, _| {
        if method == "GET" {
            (200, "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>bucket</Name><IsTruncated>false</IsTruncated><Contents><Key>a</Key><Size>1</Size></Contents></ListBucketResult>".to_string())
        } else {
            (200, "<?xml version=\"1.0\" encoding=\"UTF-8\"?><DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Error><Key>a</Key><Code>AccessDenied</Code><Message>m</Message></Error></DeleteResult>".to_string())
        }
    })
    .await;
    let algo = S3Algo::with_config(s3, fast_config());
    let err = algo
        .list_prefix("bucket".into(), None)
        .delete_all(|_| async {}, |_| async {})
        .await
        .unwrap_err();
    match err {
        Error::DeleteObjectsPartial { errors, class } => {
            assert_eq!(class, ErrorClass::Permanent);
            assert_eq!(errors[0].key.as_deref(), Some("a"));
            assert_eq!(errors[0].code.as_deref(), Some("AccessDenied"));
        }
        e => panic!("Unexpected error {}", e),
    }
}

/// When one request is throttled, other concurrent requests must wait too.
#[tokio::test(start_paused = true)]
async fn test_throttling_pauses_all_requests() {
    let throttle = Arc::new(Throttle::default());
    let cfg = AlgorithmConfig {
        throttle_backoff: 10.0,
        max_retry_backoff: 10.0,
        ..Default::default()
    };
    let timeout = || {
        Arc::new(Mutex::new(TimeoutState::new(
            cfg.clone(),
            SpecificTimings::default_for_objects(),
        )))
    };
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts2 = attempts.clone();
    let start = tokio::time::Instant::now();

    // Request 1: throttled once, then succeeds
    let throttled = s3_request(
        move || {
            let attempts = attempts2.clone();
            async move {
                Ok((
                    async move {
                        if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                            Err(Error::Sdk {
                                source: "SlowDown".into(),
                                class: ErrorClass::Throttling,
                            })
                        } else {
                            Ok(())
                        }
                    },
                    1,
                ))
            }
        },
        |_, size| size,
        cfg.clone(),
        timeout(),
        throttle.clone(),
    );
    // Request 2: starts after request 1 was throttled
    let other = {
        let throttle = throttle.clone();
        let cfg = cfg.clone();
        let timeout = timeout();
        async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            s3_request(
                move || async move { Ok((async move { Ok(start.elapsed()) }, 1)) },
                |_, size| size,
                cfg,
                timeout,
                throttle,
            )
            .await
        }
    };
    let (throttled, other) = futures::join!(throttled, other);
    throttled.unwrap();
    let (_, other_sent_at) = other.unwrap();
    // Throttling backoff is in [5, 10] seconds
    assert!(
        other_sent_at >= Duration::from_secs(5),
        "Request was sent after {:?}, during throttling",
        other_sent_at
    );
}

#[test]
fn test_error_classification() {
    use err::classify;
    assert_eq!(
        classify(Some("SlowDown"), Some(503)),
        ErrorClass::Throttling
    );
    assert_eq!(classify(None, Some(503)), ErrorClass::Throttling);
    assert_eq!(
        classify(Some("InternalError"), Some(500)),
        ErrorClass::Transient
    );
    assert_eq!(classify(None, Some(502)), ErrorClass::Transient);
    assert_eq!(
        classify(Some("NoSuchKey"), Some(404)),
        ErrorClass::Permanent
    );
    assert_eq!(
        classify(Some("AccessDenied"), Some(403)),
        ErrorClass::Permanent
    );
    assert_eq!(
        classify(Some("PreconditionFailed"), Some(412)),
        ErrorClass::Permanent
    );
}

#[test]
fn test_retry_backoff_has_jitter_and_cap() {
    let cfg = AlgorithmConfig::default();
    for attempt in 1..20 {
        let d = (cfg.throttle_backoff * 2f64.powi(attempt as i32 - 1)).min(cfg.max_retry_backoff);
        let backoff = retry_backoff(&cfg, ErrorClass::Throttling, attempt).as_secs_f64();
        assert!(
            backoff >= d / 2.0 && backoff <= d,
            "{} not in [{}, {}]",
            backoff,
            d / 2.0,
            d
        );
    }
    let backoffs = (0..10)
        .map(|_| retry_backoff(&cfg, ErrorClass::Transient, 3))
        .collect::<std::collections::HashSet<_>>();
    assert!(backoffs.len() > 1, "No jitter");
}
