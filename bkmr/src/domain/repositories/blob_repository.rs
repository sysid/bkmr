// bkmr/src/domain/repositories/blob_repository.rs
use crate::domain::blob::{Blob, BlobInfo};
use crate::domain::error::DomainResult;

/// Storage of the images that bookmark content references as `bkmr-blob:<sha256>`
pub trait BlobRepository: std::fmt::Debug + Send + Sync {
    /// Store bytes under their sha256 and return it. Bytes already stored are left as they are,
    /// with the time they were first stored.
    fn put(&self, data: &[u8], mime: &str) -> DomainResult<String>;

    /// The blob stored under a sha, if any
    fn get(&self, sha: &str) -> DomainResult<Option<Blob>>;

    /// Every stored blob without its bytes, largest first
    fn list(&self) -> DomainResult<Vec<BlobInfo>>;

    /// The shas among `shas` that are not stored, in the given order
    fn missing(&self, shas: &[String]) -> DomainResult<Vec<String>>;
}
