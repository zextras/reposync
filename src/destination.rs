use aws_sdk_cloudfront::types::{InvalidationBatch, Paths};
use aws_sdk_s3::error::{DisplayErrorContext, ProvideErrorMetadata};
use aws_sdk_s3::primitives::ByteStream;
use std::fs::File;
use std::io::{Error, ErrorKind, Read};
use std::path::Path;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::config::{DestinationConfig, GeneralConfig};

pub trait Destination {
    fn upload(&mut self, path: &str, file: File) -> Result<(), std::io::Error>;
    fn delete(&mut self, path: &str) -> Result<(), std::io::Error>;
    fn invalidate(&mut self, paths: Vec<String>) -> Result<(), std::io::Error>;
    fn name(&self) -> String;
}

pub fn create_destination(
    general: &GeneralConfig,
    destination: &DestinationConfig,
) -> Result<Box<dyn Destination>, std::io::Error> {
    if let Some(s3) = &destination.s3 {
        let (access_key, access_key_secret) = s3
            .get_aws_credentials()
            .expect("cannot read aws cred, should be already validated");

        Ok(Box::new(S3Destination::new(
            &s3.path,
            &s3.s3_endpoint,
            &s3.s3_bucket,
            s3.cloudfront_endpoint.clone(),
            s3.cloudfront_distribution_id.clone(),
            &s3.region_name,
            &access_key,
            &access_key_secret,
            general.max_retries,
            Duration::from_secs(general.retry_sleep),
        )))
    } else {
        let local = destination
            .local
            .as_ref()
            .expect("destination must be s3 or local");
        Ok(Box::new(LocalDestination::new(&local.path)?))
    }
}

pub struct LocalDestination {
    pub path: String,
}

impl LocalDestination {
    pub fn new(path: &str) -> Result<Self, std::io::Error> {
        std::fs::create_dir_all(path)?;
        Ok(LocalDestination { path: path.into() })
    }
}

impl Destination for LocalDestination {
    fn upload(&mut self, path: &str, mut file: File) -> Result<(), Error> {
        let s_path = format!("{}/{}", self.path, path);
        let path = Path::new(&s_path);
        log::info!("writing {}", &s_path);
        std::fs::create_dir_all(path.parent().unwrap())?;
        let mut writer = File::create(path)?;
        std::io::copy(&mut file, &mut writer)?;
        Ok(())
    }

    fn delete(&mut self, path: &str) -> Result<(), Error> {
        let path = format!("{}/{}", self.path, path);
        log::info!("deleting {}", &path);
        std::fs::remove_file(&path)
    }

    fn invalidate(&mut self, _paths: Vec<String>) -> Result<(), Error> {
        Ok(())
    }

    fn name(&self) -> String {
        "local".into()
    }
}

pub struct S3Destination {
    pub path: String,
    pub s3_bucket: String,
    pub s3_endpoint: String,
    pub cloudfront_arn: Option<String>,
    pub max_retries: u32,
    pub retry_sleep: Duration,
    s3_client: aws_sdk_s3::Client,
    cloudfront_client: Option<aws_sdk_cloudfront::Client>,
}

impl S3Destination {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        path: &str,
        s3_endpoint: &str,
        s3_bucket: &str,
        cloudfront_endpoint: Option<String>,
        cloudfront_arn: Option<String>,
        region_name: &str,
        access_key_id: &str,
        access_key_secret: &str,
        max_retries: u32,
        retry_sleep: Duration,
    ) -> S3Destination {
        let s3_creds = aws_sdk_s3::config::Credentials::new(
            access_key_id,
            access_key_secret,
            None,
            None,
            "reposync-static",
        );
        let s3_config = aws_sdk_s3::config::Builder::new()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .credentials_provider(s3_creds.clone())
            .region(aws_sdk_s3::config::Region::new(region_name.to_string()))
            .endpoint_url(s3_endpoint)
            .force_path_style(true)
            .build();
        let s3_client = aws_sdk_s3::Client::from_conf(s3_config);

        let cloudfront_client = if cloudfront_arn.is_some() {
            let cf_endpoint = cloudfront_endpoint
                .as_deref()
                .unwrap_or("https://cloudfront.amazonaws.com");
            let cf_creds = aws_sdk_cloudfront::config::Credentials::new(
                access_key_id,
                access_key_secret,
                None,
                None,
                "reposync-static",
            );
            let cf_config = aws_sdk_cloudfront::config::Builder::new()
                .behavior_version(aws_sdk_cloudfront::config::BehaviorVersion::latest())
                .credentials_provider(cf_creds)
                .region(aws_sdk_cloudfront::config::Region::new(
                    "us-east-1".to_string(),
                ))
                .endpoint_url(cf_endpoint)
                .build();
            Some(aws_sdk_cloudfront::Client::from_conf(cf_config))
        } else {
            None
        };

        Self {
            path: path.into(),
            s3_bucket: s3_bucket.into(),
            s3_endpoint: s3_endpoint.into(),
            cloudfront_arn,
            max_retries,
            retry_sleep,
            s3_client,
            cloudfront_client,
        }
    }

    fn s3_path(&self, path: &str) -> String {
        if self.path.is_empty() {
            path.into()
        } else {
            format!("{}/{}", &self.path, path)
        }
    }

    /// Absolute distribution path for a CloudFront invalidation entry.
    ///
    /// The CloudFront cache key is the URI after the viewer-request function
    /// has rewritten it, which is the destination path — so prefixing the
    /// repo-relative path with `path` yields exactly the key to purge.
    fn invalidation_path(&self, path: &str) -> String {
        format!("/{}", self.s3_path(path))
    }
}

/// Helper: run an async future on the current thread using a one-shot tokio
/// runtime.  The callers (upload / delete / invalidate) are invoked from
/// synchronous code so we cannot simply `.await`.
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => h.block_on(future),
        Err(_) => tokio::runtime::Runtime::new()
            .expect("failed to create tokio runtime")
            .block_on(future),
    }
}

/// Semver prefixes of the public repositories bucket (`bundles/` followed by
/// a digit, e.g. `bundles/26.9.2-rc1/`) are write-once: the bucket policy
/// denies a PutObject there unless it carries `If-None-Match: *`.
/// `bundles/dev/` and every other root stay unconditional.
fn is_write_once_key(key: &str) -> bool {
    key.strip_prefix("bundles/")
        .and_then(|rest| rest.chars().next())
        .is_some_and(|c| c.is_ascii_digit())
}

impl S3Destination {
    /// A conditional PUT got 412: the key already exists. Identical content
    /// (same size and MD5 = ETag of a single-part upload) counts as uploaded,
    /// so re-running the same sync succeeds; anything else is an error.
    /// Re-reads `file` so the upload path holds a single buffer.
    fn verify_existing(&self, key: &str, file: &mut File) -> Result<(), Error> {
        let mut buf = Vec::new();
        file.seek_to_start()?;
        file.read_to_end(&mut buf)?;
        let head =
            crate::retry::retry_with_backoff(self.max_retries, self.retry_sleep, "head", || {
                block_on(
                    self.s3_client
                        .head_object()
                        .bucket(&self.s3_bucket)
                        .key(key)
                        .send(),
                )
                .map_err(|e| DisplayErrorContext(e).to_string())
            })
            .map_err(std::io::Error::other)?;

        let md5 = openssl::hash::hash(openssl::hash::MessageDigest::md5(), &buf)?;
        let local_etag = data_encoding::HEXLOWER.encode(&md5);
        let remote_etag = head.e_tag().unwrap_or_default().trim_matches('"');
        let remote_size = head.content_length().unwrap_or(-1);

        if remote_size == buf.len() as i64 && remote_etag == local_etag {
            log::info!("{} already exists with identical content, skipping", key);
            Ok(())
        } else {
            Err(std::io::Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "{} already exists in a write-once prefix with different content \
                     (remote {} bytes, etag {}; local {} bytes, md5 {})",
                    key,
                    remote_size,
                    remote_etag,
                    buf.len(),
                    local_etag
                ),
            ))
        }
    }
}

impl Destination for S3Destination {
    fn upload(&mut self, path: &str, mut file: File) -> Result<(), Error> {
        let key = self.s3_path(path);
        let write_once = is_write_once_key(&key);

        // Ok(false): the key already exists (412 on a conditional PUT). Not
        // retried: the outcome cannot change.
        let created =
            crate::retry::retry_with_backoff(self.max_retries, self.retry_sleep, "upload", || {
                // Read the file into memory for the upload body; the buffer is
                // moved into the ByteStream, so only one copy is held.
                let mut buf = Vec::new();
                file.seek_to_start()?;
                file.read_to_end(&mut buf)?;

                log::info!("uploading {}/{}/{}", self.s3_endpoint, self.s3_bucket, key);

                let result = block_on(
                    self.s3_client
                        .put_object()
                        .bucket(&self.s3_bucket)
                        .key(&key)
                        .set_if_none_match(write_once.then(|| "*".to_string()))
                        .body(ByteStream::from(buf))
                        .send(),
                );

                match result {
                    Ok(_) => Ok(true),
                    Err(e)
                        if write_once
                            && e.as_service_error().and_then(|se| se.code())
                                == Some("PreconditionFailed") =>
                    {
                        Ok(false)
                    }
                    Err(e) => Err(std::io::Error::other(format!(
                        "upload failed: {}",
                        DisplayErrorContext(e)
                    ))),
                }
            })
            .map_err(std::io::Error::other)?;

        if created {
            Ok(())
        } else {
            self.verify_existing(&key, &mut file)
        }
    }

    fn delete(&mut self, path: &str) -> Result<(), Error> {
        crate::retry::retry_with_backoff(self.max_retries, self.retry_sleep, "delete", || {
            log::info!(
                "deleting {}/{}/{}",
                &self.s3_endpoint,
                self.s3_bucket,
                self.s3_path(path)
            );

            let result = block_on(
                self.s3_client
                    .delete_object()
                    .bucket(&self.s3_bucket)
                    .key(self.s3_path(path))
                    .send(),
            );

            match result {
                Ok(_) => Ok(()),
                Err(e) => Err(std::io::Error::other(format!("delete failed: {}", e))),
            }
        })
        .map_err(std::io::Error::other)
    }

    fn invalidate(&mut self, paths: Vec<String>) -> Result<(), Error> {
        let client = match &self.cloudfront_client {
            Some(c) => c,
            None => {
                for path in paths {
                    log::debug!("skipping cloudfront invalidation for {}", path);
                }
                return Ok(());
            }
        };

        if paths.is_empty() {
            return Ok(());
        }

        crate::retry::retry_with_backoff(self.max_retries, self.retry_sleep, "invalidate", || {
            for path in &paths {
                log::info!("invalidating {}", path);
            }

            let items: Vec<String> = paths.iter().map(|p| self.invalidation_path(p)).collect();

            let invalidation_paths = Paths::builder()
                .quantity(paths.len() as i32)
                .set_items(Some(items))
                .build()
                .map_err(|e| std::io::Error::other(format!("failed to build Paths: {}", e)))?;

            let batch = InvalidationBatch::builder()
                .caller_reference(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_millis()
                        .to_string(),
                )
                .paths(invalidation_paths)
                .build()
                .map_err(|e| {
                    std::io::Error::other(format!("failed to build InvalidationBatch: {}", e))
                })?;

            let result = block_on(
                client
                    .create_invalidation()
                    .distribution_id(self.cloudfront_arn.as_deref().unwrap())
                    .invalidation_batch(batch)
                    .send(),
            );

            match result {
                Ok(_) => Ok(()),
                Err(e) => Err(std::io::Error::other(format!(
                    "cloudfront invalidation failed: {}",
                    e
                ))),
            }
        })
        .map_err(std::io::Error::other)
    }

    fn name(&self) -> String {
        format!("{}/{}", self.s3_endpoint, self.s3_bucket)
    }
}

/// Extension trait to seek a File to the beginning.
trait SeekToStart {
    fn seek_to_start(&mut self) -> Result<(), Error>;
}

impl SeekToStart for File {
    fn seek_to_start(&mut self) -> Result<(), Error> {
        use std::io::{Seek, SeekFrom};
        self.seek(SeekFrom::Start(0))?;
        Ok(())
    }
}

#[cfg(test)]
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
pub struct MemoryDestination {
    path: String,
    map: BTreeMap<String, Vec<u8>>,
    delete_set: BTreeSet<String>,
    invalidation_set: BTreeSet<String>,
}
#[cfg(test)]
impl MemoryDestination {
    pub fn new(path: &str) -> Self {
        Self {
            path: path.into(),
            map: BTreeMap::new(),
            delete_set: BTreeSet::new(),
            invalidation_set: BTreeSet::new(),
        }
    }

    pub fn explode(
        &self,
    ) -> (
        BTreeMap<String, Vec<u8>>,
        BTreeSet<String>,
        BTreeSet<String>,
    ) {
        (
            self.map.clone(),
            self.delete_set.clone(),
            self.invalidation_set.clone(),
        )
    }

    pub fn print(&self) {
        self.map.iter().for_each(|(k, v)| {
            println!("file[{:04}]: {}", v.len(), k);
        });

        self.delete_set.iter().for_each(|k| {
            println!("deletion: {}", k);
        });

        self.invalidation_set.iter().for_each(|k| {
            println!("invalidation: {}", k);
        });
    }
}

#[cfg(test)]
impl Destination for MemoryDestination {
    fn upload(&mut self, path: &str, mut file: File) -> Result<(), Error> {
        let mut vec = Vec::new();
        file.read_to_end(&mut vec)?;
        self.map.insert(format!("{}/{}", &self.path, path), vec);
        Ok(())
    }

    fn delete(&mut self, path: &str) -> Result<(), Error> {
        self.delete_set.insert(format!("{}/{}", &self.path, path));
        Ok(())
    }

    fn invalidate(&mut self, paths: Vec<String>) -> Result<(), Error> {
        paths.iter().for_each(|path| {
            self.invalidation_set
                .insert(format!("{}/{}", &self.path, path));
        });
        Ok(())
    }

    fn name(&self) -> String {
        "memory".into()
    }
}

#[cfg(test)]
mod tests {
    use super::{is_write_once_key, Destination, S3Destination};
    use aws_sdk_s3::error::ErrorMetadata;
    use aws_sdk_s3::operation::head_object::HeadObjectOutput;
    use aws_sdk_s3::operation::put_object::{PutObjectError, PutObjectOutput};
    use aws_sdk_s3::Client;
    use aws_smithy_mocks::{create_mock_http_client, mock, MockResponseInterceptor, Rule};
    use std::io::{ErrorKind, Write};
    use std::time::Duration;

    const CONTENT: &[u8] = b"package bytes";
    // md5(CONTENT)
    const CONTENT_MD5: &str = "92b5ee36dd2ec180e12bf3344f9cf676";

    /// S3Destination whose client answers only from `rules` (MatchAny): a
    /// request no rule matches fails the upload.
    fn mocked_destination(path: &str, rules: &[&Rule]) -> S3Destination {
        let interceptor = rules
            .iter()
            .fold(MockResponseInterceptor::new(), |i, r| i.with_rule(r));
        let config = aws_sdk_s3::config::Builder::new()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "key", "secret", None, None, "test",
            ))
            .region(aws_sdk_s3::config::Region::new("eu-west-1"))
            .http_client(create_mock_http_client())
            .interceptor(interceptor)
            .build();
        S3Destination {
            path: path.into(),
            s3_bucket: "bucket".into(),
            s3_endpoint: "https://s3.eu-west-1.amazonaws.com".into(),
            cloudfront_arn: None,
            max_retries: 1,
            retry_sleep: Duration::ZERO,
            s3_client: Client::from_conf(config),
            cloudfront_client: None,
        }
    }

    fn content_file() -> std::fs::File {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(CONTENT).unwrap();
        f
    }

    fn put(
        key: &'static str,
        conditional: bool,
    ) -> aws_smithy_mocks::RuleBuilder<
        aws_sdk_s3::operation::put_object::PutObjectInput,
        PutObjectOutput,
        PutObjectError,
    > {
        mock!(Client::put_object).match_requests(move |r| {
            r.key() == Some(key) && (r.if_none_match() == Some("*")) == conditional
        })
    }

    fn precondition_failed() -> PutObjectError {
        PutObjectError::generic(ErrorMetadata::builder().code("PreconditionFailed").build())
    }

    fn head(key: &'static str, size: i64, etag: &'static str) -> Rule {
        mock!(Client::head_object)
            .match_requests(move |r| r.key() == Some(key))
            .then_output(move || {
                HeadObjectOutput::builder()
                    .content_length(size)
                    .e_tag(format!("\"{}\"", etag))
                    .build()
            })
    }

    #[test]
    fn write_once_keys_are_digit_led_bundles() {
        assert!(is_write_once_key(
            "bundles/26.9.2/rhel9/repodata/repomd.xml"
        ));
        assert!(is_write_once_key("bundles/26.9.2-rc1/ubuntu/pool/a.deb"));
        assert!(!is_write_once_key("bundles/dev/rhel9/repodata/repomd.xml"));
        assert!(!is_write_once_key("bundles/rhel9/repodata/repomd.xml"));
        assert!(!is_write_once_key("release/ubuntu/dists/jammy/InRelease"));
        assert!(!is_write_once_key("26.9.2/bundles/x"));
        assert!(!is_write_once_key("bundles/"));
    }

    #[test]
    fn new_key_in_semver_prefix_is_conditional() {
        let rule = put("bundles/26.9.9/rhel9/a.rpm", true)
            .then_output(|| PutObjectOutput::builder().build());
        let mut d = mocked_destination("bundles/26.9.9/rhel9", &[&rule]);
        d.upload("a.rpm", content_file()).unwrap();
        assert_eq!(1, rule.num_calls());
    }

    #[test]
    fn existing_identical_key_counts_as_uploaded() {
        let put_rule = put("bundles/26.9.9/rhel9/a.rpm", true).then_error(precondition_failed);
        let head_rule = head(
            "bundles/26.9.9/rhel9/a.rpm",
            CONTENT.len() as i64,
            CONTENT_MD5,
        );
        let mut d = mocked_destination("bundles/26.9.9/rhel9", &[&put_rule, &head_rule]);
        d.upload("a.rpm", content_file()).unwrap();
        assert_eq!(1, put_rule.num_calls());
        assert_eq!(1, head_rule.num_calls());
    }

    #[test]
    fn existing_key_with_different_content_fails_naming_the_key() {
        let put_rule = put("bundles/26.9.9/rhel9/a.rpm", true).then_error(precondition_failed);
        let head_rule = head(
            "bundles/26.9.9/rhel9/a.rpm",
            CONTENT.len() as i64,
            "00000000000000000000000000000000",
        );
        let mut d = mocked_destination("bundles/26.9.9/rhel9", &[&put_rule, &head_rule]);
        let err = d.upload("a.rpm", content_file()).unwrap_err();
        assert_eq!(ErrorKind::AlreadyExists, err.kind());
        assert!(err.to_string().contains("bundles/26.9.9/rhel9/a.rpm"));
    }

    #[test]
    fn existing_key_with_different_size_fails() {
        let put_rule = put("bundles/26.9.9/rhel9/a.rpm", true).then_error(precondition_failed);
        let head_rule = head("bundles/26.9.9/rhel9/a.rpm", 1, CONTENT_MD5);
        let mut d = mocked_destination("bundles/26.9.9/rhel9", &[&put_rule, &head_rule]);
        let err = d.upload("a.rpm", content_file()).unwrap_err();
        assert_eq!(ErrorKind::AlreadyExists, err.kind());
    }

    #[test]
    fn other_prefixes_stay_unconditional() {
        for (prefix, key) in [
            ("bundles/dev/rhel9", "bundles/dev/rhel9/a.rpm"),
            ("release/rhel9", "release/rhel9/a.rpm"),
        ] {
            let rule = put(key, false).then_output(|| PutObjectOutput::builder().build());
            let mut d = mocked_destination(prefix, &[&rule]);
            d.upload("a.rpm", content_file()).unwrap();
            assert_eq!(1, rule.num_calls());
        }
    }

    #[test]
    fn precondition_failed_outside_semver_prefix_is_an_error() {
        let rule = put("bundles/dev/rhel9/a.rpm", false).then_error(precondition_failed);
        let mut d = mocked_destination("bundles/dev/rhel9", &[&rule]);
        assert!(d.upload("a.rpm", content_file()).is_err());
    }

    fn destination(path: &str) -> S3Destination {
        S3Destination::new(
            path,
            "https://s3.eu-west-1.amazonaws.com",
            "zextras-public-repositories",
            None,
            None,
            "eu-west-1",
            "key",
            "secret",
            3,
            Duration::from_secs(1),
        )
    }

    /// The exact strings handed to CreateInvalidation. These are CloudFront
    /// cache keys, so they must be absolute and carry the destination prefix.
    #[test]
    fn invalidation_paths_are_absolute_and_prefixed() {
        assert_eq!(
            "/bundles/26.6.1-rc5/rhel9/repodata/*",
            destination("bundles/26.6.1-rc5/rhel9").invalidation_path("repodata/*")
        );
        assert_eq!(
            "/release/ubuntu/dists/*",
            destination("release/ubuntu").invalidation_path("dists/*")
        );
        assert_eq!(
            "/repodata/*",
            destination("").invalidation_path("repodata/*")
        );
    }
}
