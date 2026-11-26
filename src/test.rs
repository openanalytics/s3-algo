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
        5,
        Arc::new(Mutex::new(TimeoutState::new(
            AlgorithmConfig::default(),
            SpecificTimings::default_for_bytes(),
        ))),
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
