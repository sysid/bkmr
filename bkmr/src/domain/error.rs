// src/domain/error.rs
use crate::domain::bookmark::BookmarkBuilderError;
use crate::domain::interpolation;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum DomainError {
    #[error("Invalid URL: {0}")]
    InvalidUrl(String),

    #[error("Invalid tag: {0}")]
    InvalidTag(String),

    #[error("Tag operation failed: {0}")]
    TagOperationFailed(String),

    #[error("Bookmark operation failed: {0}")]
    BookmarkOperationFailed(String),

    #[error("Bookmark not found: {0}")]
    BookmarkNotFound(String),

    #[error("Cannot fetch metadata: {0}")]
    CannotFetchMetadata(String),

    #[error("Configuration error: {0}")]
    ConfigurationError(String),

    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    #[error("File system error: {0}")]
    FileSystemError(String),

    // Transparent: the wrapped error says what went wrong; a layer name tells the user nothing
    #[error(transparent)]
    RepositoryError(#[from] RepositoryError),

    #[error("Interpolation error: {0}")]
    Interpolation(#[from] interpolation::errors::InterpolationError),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Serialization error: {0}")]
    SerializationError(String),

    #[error("Deserialization error: {0}")]
    DeserializationError(String),

    /// Content references images that are not stored, by sha
    #[error("Content references images that are not stored: {}; store them first with bkmr blob put", .0.join(", "))]
    MissingBlobs(Vec<String>),

    #[error("{0}")]
    Other(String),
}

// New repository error enum to represent generic repository errors
#[derive(Error, Debug)]
pub enum RepositoryError {
    #[error("Entity not found: {0}")]
    NotFound(String),

    #[error("Database error: {0}")]
    Database(String),

    #[error("Connection error: {0}")]
    Connection(String),

    #[error("Query error: {0}")]
    Query(String),

    #[error("Constraint violation: {0}")]
    Constraint(String),

    // No prefix, like the Other variants of the other error enums: the message says it all
    #[error("{0}")]
    Other(String),
}

// Add a context method to DomainError for better error context
impl DomainError {
    pub fn context<C: Into<String>>(self, context: C) -> Self {
        match self {
            DomainError::Other(msg) => DomainError::Other(format!("{}: {}", context.into(), msg)),
            DomainError::BookmarkOperationFailed(msg) => {
                DomainError::BookmarkOperationFailed(format!("{}: {}", context.into(), msg))
            }
            DomainError::ConfigurationError(msg) => {
                DomainError::ConfigurationError(format!("{}: {}", context.into(), msg))
            }
            DomainError::PermissionDenied(msg) => {
                DomainError::PermissionDenied(format!("{}: {}", context.into(), msg))
            }
            DomainError::FileSystemError(msg) => {
                DomainError::FileSystemError(format!("{}: {}", context.into(), msg))
            }
            DomainError::RepositoryError(err) => {
                DomainError::RepositoryError(RepositoryError::context(err, context))
            }
            // Kept as is, context dropped: callers match the variant to explain where the images
            // went, and the message already names every missing sha
            err @ DomainError::MissingBlobs(_) => err,
            // Add more specific handling for other error types as needed
            err => DomainError::Other(format!("{}: {}", context.into(), err)),
        }
    }
}

// Add a context method to RepositoryError
impl RepositoryError {
    pub fn context<C: Into<String>>(self, context: C) -> Self {
        match self {
            RepositoryError::Other(msg) => {
                RepositoryError::Other(format!("{}: {}", context.into(), msg))
            }
            RepositoryError::Database(msg) => {
                RepositoryError::Database(format!("{}: {}", context.into(), msg))
            }
            RepositoryError::NotFound(msg) => {
                RepositoryError::NotFound(format!("{}: {}", context.into(), msg))
            }
            err => RepositoryError::Other(format!("{}: {}", context.into(), err)),
        }
    }
}

// Common result type
pub type DomainResult<T> = Result<T, DomainError>;

impl From<BookmarkBuilderError> for DomainError {
    fn from(e: BookmarkBuilderError) -> Self {
        DomainError::BookmarkOperationFailed(e.to_string())
    }
}

impl From<crate::lsp::services::SnippetError> for DomainError {
    fn from(e: crate::lsp::services::SnippetError) -> Self {
        DomainError::Other(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn given_query_error_with_context_when_displayed_then_no_repository_layer_prefix() {
        let error = DomainError::RepositoryError(RepositoryError::Query(
            "fts5: syntax error near \"+\"".to_string(),
        ))
        .context("performing hybrid search on bookmarks");

        assert_eq!(
            error.to_string(),
            "performing hybrid search on bookmarks: Query error: fts5: syntax error near \"+\""
        );
    }

    #[test]
    fn given_missing_blobs_with_context_when_wrapped_then_keeps_the_variant_and_the_shas() {
        let error = DomainError::MissingBlobs(vec!["ab12".to_string()])
            .context("updating bookmark with ID 5");

        assert!(
            matches!(error, DomainError::MissingBlobs(ref shas) if shas == &vec!["ab12".to_string()]),
            "expected MissingBlobs([ab12]), got {error:?}"
        );
    }

    #[test]
    fn given_other_repository_error_when_wrapped_in_domain_error_then_no_repository_layer_prefix() {
        let error = DomainError::RepositoryError(RepositoryError::Other(
            "performing FTS search: Database error: no such column: bar".to_string(),
        ));

        assert_eq!(
            error.to_string(),
            "performing FTS search: Database error: no such column: bar"
        );
    }
}
