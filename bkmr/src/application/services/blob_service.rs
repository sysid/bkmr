// src/application/services/blob_service.rs
use std::sync::Arc;

use crate::application::error::{ApplicationError, ApplicationResult};
use crate::domain::blob::{parse_sha, sha256_hex, sniff_image_mime, Blob, REF_PREFIX};
use crate::domain::error_context::ApplicationErrorContext;
use crate::domain::repositories::blob_repository::BlobRepository;
use tracing::instrument;

/// Stores and returns the images that markdown notes reference as `bkmr-blob:<sha256>`. The
/// trust boundary for image bytes: only raster formats get in, since they end up in a page the
/// browser renders.
pub trait BlobService: Send + Sync {
    /// Store an image and return its reference `bkmr-blob:<sha256>`. Rejects anything that is not
    /// PNG, JPEG, GIF or WebP, and anything over the configured size limit.
    fn put(&self, data: &[u8]) -> ApplicationResult<String>;

    /// The stored image under a bare sha or a full reference
    fn get(&self, sha_or_ref: &str) -> ApplicationResult<Blob>;

    /// Store an image carried by a backup, after checking that its bytes are an image and match
    /// its sha. No size limit: a lowered limit must not make old backups unrestorable.
    fn restore(&self, blob: &Blob) -> ApplicationResult<()>;
}

#[derive(Debug)]
pub struct BlobServiceImpl {
    repository: Arc<dyn BlobRepository>,
    /// Largest image `put` accepts, in bytes (`[blobs] max_size`)
    max_size: u64,
}

impl BlobServiceImpl {
    pub fn new(repository: Arc<dyn BlobRepository>, max_size: u64) -> Self {
        Self {
            repository,
            max_size,
        }
    }
}

/// The MIME type of `data` if it is an accepted image, else the error that says why it is not
fn image_mime(data: &[u8]) -> ApplicationResult<&'static str> {
    sniff_image_mime(data).ok_or_else(|| {
        ApplicationError::Validation(
            "not a PNG, JPEG, GIF or WebP image: only these are stored (SVG is not, it can carry \
             script)"
                .to_string(),
        )
    })
}

impl BlobService for BlobServiceImpl {
    #[instrument(skip(self, data), level = "debug", fields(len = data.len()))]
    fn put(&self, data: &[u8]) -> ApplicationResult<String> {
        let mime = image_mime(data)?;
        let len = data.len() as u64;
        if len > self.max_size {
            return Err(ApplicationError::Validation(format!(
                "image is {} bytes, over the limit of {} bytes ([blobs] max_size in config.toml)",
                len, self.max_size
            )));
        }
        let sha = self
            .repository
            .put(data, mime)
            .app_context("storing image")?;
        Ok(format!("{REF_PREFIX}{sha}"))
    }

    #[instrument(skip(self), level = "debug")]
    fn get(&self, sha_or_ref: &str) -> ApplicationResult<Blob> {
        let sha = parse_sha(sha_or_ref).ok_or_else(|| {
            ApplicationError::Validation(format!(
                "'{sha_or_ref}' is no image sha: expected 64 lower-case hex, bare or as \
                 {REF_PREFIX}<sha>"
            ))
        })?;
        self.repository
            .get(&sha)
            .app_context("reading image")?
            .ok_or_else(|| ApplicationError::Other(format!("No image stored under {sha}")))
    }

    #[instrument(skip(self, blob), level = "debug", fields(sha = %blob.sha256))]
    fn restore(&self, blob: &Blob) -> ApplicationResult<()> {
        // Both checks before the write, so a damaged or edited backup never stores anything
        let mime = image_mime(&blob.data)?;
        let actual = sha256_hex(&blob.data);
        if actual != blob.sha256 {
            return Err(ApplicationError::Validation(format!(
                "image {} in the backup does not match its bytes (sha256 {}): the backup was \
                 changed",
                blob.sha256, actual
            )));
        }
        // The sniffed type, not the one the backup names: the bytes decide what is served
        self.repository
            .put(&blob.data, mime)
            .app_context("restoring image")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::domain::blob::sha256_hex;
    use crate::util::testing::{init_test_env, setup_test_db, EnvGuard};

    const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

    /// A PNG of exactly `len` bytes: the magic number, then filler that makes each image unique
    fn png_of_len(len: usize, seed: u8) -> Vec<u8> {
        let mut bytes = PNG_MAGIC.to_vec();
        bytes.resize(len, seed);
        bytes
    }

    fn service_with_limit(max_size: u64) -> (BlobServiceImpl, Arc<dyn BlobRepository>) {
        let repository: Arc<dyn BlobRepository> = Arc::new(setup_test_db());
        (
            BlobServiceImpl::new(repository.clone(), max_size),
            repository,
        )
    }

    fn is_stored(repository: &Arc<dyn BlobRepository>, data: &[u8]) -> bool {
        repository.get(&sha256_hex(data)).unwrap().is_some()
    }

    #[test]
    fn given_svg_when_put_then_rejects_naming_the_reason_and_stores_nothing() {
        // Arrange: an SVG can carry script into the rendered page
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, repository) = service_with_limit(65536);
        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>";

        // Act
        let err = service.put(svg).unwrap_err().to_string();

        // Assert
        assert!(
            err.contains("PNG, JPEG, GIF or WebP"),
            "names the reason: {err}"
        );
        assert!(!is_stored(&repository, svg), "nothing stored");
    }

    #[test]
    fn given_empty_input_when_put_then_rejects_and_stores_nothing() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, repository) = service_with_limit(65536);

        // Act
        let err = service.put(b"").unwrap_err().to_string();

        // Assert
        assert!(
            err.contains("PNG, JPEG, GIF or WebP"),
            "names the reason: {err}"
        );
        assert!(!is_stored(&repository, b""), "nothing stored");
    }

    #[test]
    fn given_text_when_put_then_rejects_and_stores_nothing() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, repository) = service_with_limit(65536);
        let text = b"just a note, not an image";

        // Act
        let err = service.put(text).unwrap_err().to_string();

        // Assert
        assert!(
            err.contains("PNG, JPEG, GIF or WebP"),
            "names the reason: {err}"
        );
        assert!(!is_stored(&repository, text), "nothing stored");
    }

    #[test]
    fn given_image_one_byte_over_the_limit_when_put_then_rejects_naming_size_and_limit() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, repository) = service_with_limit(65536);
        let image = png_of_len(65537, 1);

        // Act
        let err = service.put(&image).unwrap_err().to_string();

        // Assert
        assert!(err.contains("65537"), "names the size: {err}");
        assert!(err.contains("65536"), "names the limit: {err}");
        assert!(!is_stored(&repository, &image), "nothing stored");
    }

    #[test]
    fn given_image_exactly_at_the_limit_when_put_then_stores_it_and_returns_its_reference() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, repository) = service_with_limit(65536);
        let image = png_of_len(65536, 2);

        // Act
        let reference = service.put(&image).unwrap();

        // Assert
        assert_eq!(reference, format!("bkmr-blob:{}", sha256_hex(&image)));
        let stored = repository.get(&sha256_hex(&image)).unwrap().unwrap();
        assert_eq!(stored.data, image);
        assert_eq!(stored.mime, "image/png");
    }

    #[test]
    fn given_limit_raised_in_config_when_put_then_accepts_image_over_the_default() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let settings: Settings = toml::from_str("[blobs]\nmax_size = 131072\n").unwrap();
        let (service, repository) = service_with_limit(settings.blobs.max_size);
        let image = png_of_len(100_000, 3);

        // Act
        let result = service.put(&image);

        // Assert
        assert!(
            result.is_ok(),
            "accepted under the raised limit: {result:?}"
        );
        assert!(is_stored(&repository, &image));
    }

    #[test]
    fn given_stored_image_when_get_by_sha_or_by_reference_then_returns_the_same_bytes() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _repository) = service_with_limit(65536);
        let image = png_of_len(100, 4);
        let reference = service.put(&image).unwrap();
        let sha = sha256_hex(&image);

        // Act
        let by_sha = service.get(&sha).unwrap();
        let by_reference = service.get(&reference).unwrap();

        // Assert
        assert_eq!(by_sha.data, image);
        assert_eq!(by_reference, by_sha);
    }

    #[test]
    fn given_sha_not_stored_when_get_then_fails_naming_it() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _repository) = service_with_limit(65536);
        let unknown = sha256_hex(b"never stored");

        // Act
        let err = service.get(&unknown).unwrap_err().to_string();

        // Assert
        assert!(err.contains(&unknown), "names the sha: {err}");
    }

    #[test]
    fn given_argument_that_is_not_a_sha_when_get_then_fails_naming_it() {
        // Arrange: upper-case hex is no sha (FR-001 defines lower-case)
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _repository) = service_with_limit(65536);
        let not_a_sha = sha256_hex(b"x").to_uppercase();

        // Act
        let err = service.get(&not_a_sha).unwrap_err().to_string();

        // Assert
        assert!(err.contains(&not_a_sha), "names the argument: {err}");
    }

    #[test]
    fn given_backup_image_over_the_limit_when_restore_then_stores_it() {
        // Arrange: a lowered limit must not make old backups unrestorable (B2)
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, repository) = service_with_limit(100);
        let image = png_of_len(1000, 5);
        let blob = Blob {
            sha256: sha256_hex(&image),
            mime: "image/png".to_string(),
            data: image.clone(),
        };

        // Act
        service.restore(&blob).unwrap();

        // Assert
        assert_eq!(repository.get(&blob.sha256).unwrap().unwrap().data, image);
    }

    #[test]
    fn given_backup_image_with_altered_bytes_when_restore_then_rejects_naming_the_sha() {
        // Arrange: bytes edited after the backup was made no longer match their sha
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, repository) = service_with_limit(65536);
        let original = png_of_len(100, 6);
        let altered = png_of_len(100, 7);
        let blob = Blob {
            sha256: sha256_hex(&original),
            mime: "image/png".to_string(),
            data: altered.clone(),
        };

        // Act
        let err = service.restore(&blob).unwrap_err().to_string();

        // Assert
        assert!(err.contains(&blob.sha256), "names the sha: {err}");
        assert!(!is_stored(&repository, &original), "nothing under the sha");
        assert!(
            !is_stored(&repository, &altered),
            "nothing under the bytes' own sha"
        );
    }

    #[test]
    fn given_backup_blob_that_is_no_image_when_restore_then_rejects_and_stores_nothing() {
        // Arrange: matching sha, but SVG bytes; a backup is input from outside like the clipboard
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, repository) = service_with_limit(65536);
        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec();
        let blob = Blob {
            sha256: sha256_hex(&svg),
            mime: "image/png".to_string(),
            data: svg.clone(),
        };

        // Act
        let err = service.restore(&blob).unwrap_err().to_string();

        // Assert
        assert!(
            err.contains("PNG, JPEG, GIF or WebP"),
            "names the reason: {err}"
        );
        assert!(!is_stored(&repository, &svg), "nothing stored");
    }
}
