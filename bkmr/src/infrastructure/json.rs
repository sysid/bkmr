// src/infrastructure/json.rs

use crate::domain::blob::Blob;
use crate::domain::bookmark::Bookmark;
use crate::domain::error::{DomainError, DomainResult};
use crate::domain::search::HybridSearchResult;
use crate::domain::tag::Tag;
use crate::util::path::extract_filename;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

#[derive(Serialize, Deserialize)]
struct TextDocument {
    id: String,
    content: String,
}

/// Fields every JSON form of a bookmark has. Tags are not among them: their shape differs.
#[derive(Serialize)]
pub struct JsonBookmarkFields {
    pub id: Option<i32>,
    pub url: String,
    pub title: String,
    pub description: String,
    pub created_at: Option<String>,
    pub verified_at: Option<String>,
}

impl JsonBookmarkFields {
    fn from_domain(bookmark: &Bookmark) -> Self {
        Self {
            id: bookmark.id,
            url: bookmark.url.to_string(),
            title: bookmark.title.to_string(),
            description: bookmark.description.to_string(),
            created_at: bookmark.created_at.map(|dt| dt.to_rfc3339()),
            verified_at: bookmark.verified_at.map(|dt| dt.to_rfc3339()),
        }
    }
}

/// One result of `hsearch --json`: tags as a comma-delimited string, with the relevance score
#[derive(Serialize)]
pub struct JsonSearchHit {
    #[serde(flatten)]
    pub fields: JsonBookmarkFields,
    pub tags: String,
    pub rrf_score: f64,
    /// Cosine similarity; omitted when the semantic search did not return this hit
    #[serde(skip_serializing_if = "Option::is_none")]
    pub similarity: Option<f64>,
    /// Omitted when the keyword search did not run (semantic mode)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyword_match: Option<bool>,
}

impl JsonSearchHit {
    pub fn from_domain(result: &HybridSearchResult) -> Self {
        Self {
            fields: JsonBookmarkFields::from_domain(&result.bookmark),
            tags: result.bookmark.formatted_tags(),
            rrf_score: result.rrf_score,
            similarity: result.similarity,
            keyword_match: result.keyword_match,
        }
    }
}

/// Structure for serializing bookmarks to JSON output
#[derive(Serialize)]
pub struct JsonBookmarkView {
    #[serde(flatten)]
    pub fields: JsonBookmarkFields,
    pub tags: Vec<String>,
    pub access_count: i32,
    pub updated_at: String,
    pub accessed_at: Option<String>,
    pub opener: Option<String>,
    pub embeddable: bool,
    /// `null` when the embedding lookup failed
    pub has_embedding: Option<bool>,
    pub content_hash: Option<String>,
    pub file_path: Option<String>,
    pub file_mtime: Option<String>,
    pub file_hash: Option<String>,
    /// The images the content references; only with `search --json --blobs`, absent otherwise
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blobs: Option<Vec<JsonBlob>>,
}

/// A stored image in a JSON backup
#[derive(Serialize, Deserialize)]
pub struct JsonBlob {
    pub sha256: String,
    pub mime: String,
    /// The bytes, standard base64
    pub data: String,
}

impl JsonBlob {
    /// The blob with its bytes decoded, as the backup carries it: not checked against its sha
    pub fn to_blob(&self) -> Result<Blob, base64::DecodeError> {
        use base64::Engine;
        Ok(Blob {
            sha256: self.sha256.clone(),
            mime: self.mime.clone(),
            data: base64::engine::general_purpose::STANDARD.decode(&self.data)?,
        })
    }
}

impl From<&Blob> for JsonBlob {
    fn from(blob: &Blob) -> Self {
        use base64::Engine;
        Self {
            sha256: blob.sha256.clone(),
            mime: blob.mime.clone(),
            data: base64::engine::general_purpose::STANDARD.encode(&blob.data),
        }
    }
}

impl JsonBookmarkView {
    /// Create from a domain `Bookmark`
    pub fn from_domain(bookmark: &Bookmark, embedded_ids: Option<&HashSet<i32>>) -> Self {
        Self {
            fields: JsonBookmarkFields::from_domain(bookmark),
            tags: bookmark
                .tags
                .iter()
                .map(|tag| tag.value().to_string())
                .collect(),
            access_count: bookmark.access_count,
            updated_at: bookmark.updated_at.to_rfc3339(),
            accessed_at: bookmark.accessed_at.map(|dt| dt.to_rfc3339()),
            opener: bookmark.opener.clone(),
            embeddable: bookmark.embeddable,
            has_embedding: bookmark.has_embedding_in(embedded_ids),
            content_hash: bookmark.content_hash_hex(),
            file_path: bookmark.file_path.clone(),
            file_mtime: bookmark
                .file_mtime
                .and_then(|mtime| chrono::DateTime::from_timestamp(mtime as i64, 0))
                .map(|dt| dt.to_rfc3339()),
            file_hash: bookmark.file_hash.clone(),
            blobs: None,
        }
    }

    /// Convert a slice of bookmarks into a vector of JSON views
    pub fn from_domain_collection(
        bookmarks: &[Bookmark],
        embedded_ids: Option<&HashSet<i32>>,
    ) -> Vec<Self> {
        bookmarks
            .iter()
            .map(|bookmark| Self::from_domain(bookmark, embedded_ids))
            .collect()
    }
}

/// Converts bookmarks to JSON and writes to standard output
/// todo: add flag for embeddings
/// Standard output is used for pipeable content without colors or formatting
pub fn write_bookmarks_as_json<T: Serialize>(views: &[T]) -> DomainResult<()> {
    let json = serde_json::to_string_pretty(&views).map_err(|e| {
        DomainError::BookmarkOperationFailed(format!(
            "Failed to serialize bookmarks to JSON: {}",
            e
        ))
    })?;

    println!("{}", json);

    // Flush stdout to ensure immediate output
    std::io::stdout().flush().map_err(|e| {
        DomainError::BookmarkOperationFailed(format!("Failed to flush stdout: {}", e))
    })?;

    Ok(())
}

/// Checks the format of a JSON string.
///
/// Validates that the JSON contains required fields: "id" and "content"
fn check_json_format(line: &str) -> DomainResult<()> {
    let record: serde_json::Value = serde_json::from_str(line)
        .map_err(|e| DomainError::CannotFetchMetadata(format!("Invalid JSON: {}", e)))?;

    if record["id"].is_null() || record["content"].is_null() {
        return Err(DomainError::CannotFetchMetadata(
            "Missing required fields (id, content)".to_string(),
        ));
    }

    Ok(())
}

/// Reads a newline-delimited JSON (NDJSON) file and creates bookmarks.
///
/// Format: {"id": "/a/b/readme.md:0", "content": "First record"}
///
/// Mappings:
/// - `id` -> URL
/// - Filename from `id` -> Title
/// - `content` -> Description
/// - "_imported_" tag added to all bookmarks
#[allow(dead_code)]
pub fn read_ndjson_file_and_create_bookmarks<P>(file_path: P) -> DomainResult<Vec<Bookmark>>
where
    P: AsRef<Path> + std::fmt::Display,
{
    let file = File::open(file_path.as_ref())
        .map_err(|e| DomainError::CannotFetchMetadata(format!("Failed to open file: {}", e)))?;

    let reader = BufReader::new(file);
    let mut bookmarks = Vec::new();

    for (i, line) in reader.lines().enumerate() {
        let line = line.map_err(|e| {
            DomainError::CannotFetchMetadata(format!("Failed to read line {}: {}", i + 1, e))
        })?;

        check_json_format(&line)?;

        let record: TextDocument = serde_json::from_str(&line).map_err(|e| {
            DomainError::CannotFetchMetadata(format!(
                "Failed to parse JSON at line {}: {}",
                i + 1,
                e
            ))
        })?;

        let id = record.id;
        let filename = extract_filename(&id);

        let tags = Tag::parse_tags(",_imported_,")?;
        let bookmark = Bookmark::new(
            &id,             // URL
            &filename,       // Title
            &record.content, // Description
            tags,            // Tags
        )?;

        bookmarks.push(bookmark);
    }

    Ok(bookmarks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::testing::{init_test_env, EnvGuard};
    use std::collections::HashSet;
    use tempfile::NamedTempFile;

    fn search_hit_json(similarity: Option<f64>, keyword_match: Option<bool>) -> serde_json::Value {
        let bookmark = crate::domain::bookmark::Bookmark::new(
            "https://example.com",
            "Example",
            "",
            HashSet::new(),
        )
        .unwrap();
        let result = HybridSearchResult::new(bookmark, 0.016, similarity, keyword_match);
        serde_json::to_value(JsonSearchHit::from_domain(&result)).unwrap()
    }

    #[test]
    fn given_hit_from_both_searches_when_serialized_then_has_similarity_and_keyword_match() {
        let json = search_hit_json(Some(0.82), Some(true));

        assert_eq!(json["similarity"], 0.82);
        assert_eq!(json["keyword_match"], true);
        assert_eq!(json["rrf_score"], 0.016);
    }

    #[test]
    fn given_hit_without_scores_when_serialized_then_keys_are_omitted() {
        // A key only appears when its search ran: `null` would read as "checked, no value"
        let json = search_hit_json(None, None);

        assert!(json.get("similarity").is_none(), "{json}");
        assert!(json.get("keyword_match").is_none(), "{json}");
    }

    #[test]
    fn given_meaning_only_hit_when_serialized_then_keyword_match_is_false() {
        let json = search_hit_json(Some(0.68), Some(false));

        assert_eq!(json["keyword_match"], false);
    }

    #[test]
    fn given_valid_json_file_when_check_format_then_returns_true() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();
        let line = r#"{"id": "/a/b/readme.md:0", "content": "First record"}"#;
        assert!(check_json_format(line).is_ok());
    }

    #[test]
    fn given_invalid_json_file_when_check_format_then_returns_false() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();
        let line = r#"{"id": "/a/b/readme.md:0"}"#; // Missing content
        assert!(check_json_format(line).is_err());

        let line = r#"{"content": "First record"}"#; // Missing id
        assert!(check_json_format(line).is_err());

        let line = "not json";
        assert!(check_json_format(line).is_err());
    }

    #[test]
    fn given_ndjson_file_when_read_then_creates_bookmarks() -> DomainResult<()> {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        // Create a temporary test file
        let mut temp_file = NamedTempFile::new()?;
        writeln!(
            temp_file,
            r#"{{"id": "/path/to/file1.md:0", "content": "Content 1"}}"#
        )
        .expect("Failed to write to temp file");
        writeln!(
            temp_file,
            r#"{{"id": "/path/to/file2.md:0", "content": "Content 2"}}"#
        )
        .expect("Failed to write to temp file");

        // Read the bookmarks from the file
        let bookmarks = read_ndjson_file_and_create_bookmarks(temp_file.path().to_str().unwrap())?;

        // Verify the result
        assert_eq!(bookmarks.len(), 2);
        assert_eq!(bookmarks[0].url, "/path/to/file1.md:0");
        assert_eq!(bookmarks[0].title, "file1.md");
        assert_eq!(bookmarks[0].description, "Content 1");
        assert!(bookmarks[0].tags.iter().any(|t| t.value() == "_imported_"));

        assert_eq!(bookmarks[1].url, "/path/to/file2.md:0");
        assert_eq!(bookmarks[1].title, "file2.md");
        assert_eq!(bookmarks[1].description, "Content 2");

        Ok(())
    }

    #[test]
    #[ignore = "This is a visual test that would output to stdout"]
    fn given_bookmarks_when_write_as_json_then_creates_valid_file() -> DomainResult<()> {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        // Create a test bookmark
        let mut tags = HashSet::new();
        tags.insert(Tag::new("test")?);

        let bookmark = Bookmark::new("https://example.com", "Example", "A test bookmark", tags)?;

        // Convert to JSON views
        let views = vec![JsonBookmarkView::from_domain(&bookmark, None)];

        // This is a visual test that would output to stdout
        // We're just checking that it executes without errors
        write_bookmarks_as_json(&views)?;
        Ok(())
    }
}
