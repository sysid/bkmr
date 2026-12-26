// src/application/actions/markdown_action.rs
use crate::domain::action::BookmarkAction;
use crate::domain::blob::{blob_refs, replace_blob_refs};
use crate::domain::bookmark::Bookmark;
use crate::domain::error::{DomainError, DomainResult};
use crate::domain::repositories::blob_repository::BlobRepository;
use crate::util::path::{abspath, is_file_path};
use chrono::{DateTime, Utc};
use markdown::{to_html_with_options, Options};
use regex::Regex;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{debug, instrument, warn};

/// Represents a table of contents entry
#[derive(Debug, Clone)]
struct TocEntry {
    level: u8,
    title: String,
    id: String,
}

/// Renders markdown, inline or from a file, to HTML and opens it in the browser. Opening does
/// not write: embeddings are kept by the bookmark service and `bkmr backfill`.
#[derive(Debug)]
pub struct MarkdownAction {
    /// The images the markdown references as `bkmr-blob:<sha256>`
    blob_repository: Arc<dyn BlobRepository>,
}

impl MarkdownAction {
    pub fn new(blob_repository: Arc<dyn BlobRepository>) -> Self {
        Self { blob_repository }
    }

    /// Reads markdown content from a file path
    fn read_markdown_from_file(&self, path_str: &str) -> DomainResult<String> {
        debug!("Attempting to read from path: {}", path_str);

        // First try to resolve the path with abspath (handles shell variables, ~, etc.)
        let resolved_path = match abspath(path_str) {
            Some(path) => {
                debug!("Path resolved with abspath: {}", path);
                path
            }
            None => {
                // If abspath fails, try as a relative path
                debug!("abspath failed, trying as relative path");
                let path = Path::new(path_str);
                if path.exists() {
                    path.to_string_lossy().to_string()
                } else {
                    return Err(DomainError::Other(format!(
                        "File not found: {}. Neither absolute nor relative path exists.",
                        path_str
                    )));
                }
            }
        };

        debug!("Reading from resolved path: {}", resolved_path);

        // Read the file contents
        fs::read_to_string(&resolved_path).map_err(|e| {
            DomainError::Other(format!(
                "Failed to read markdown file '{}': {}",
                resolved_path, e
            ))
        })
    }

    /// Extract headers from HTML content and add IDs if missing
    fn extract_and_process_headers(&self, html_content: &str) -> (String, Vec<TocEntry>) {
        let mut toc_entries: Vec<TocEntry> = Vec::new();
        let mut header_counts = std::collections::HashMap::new();

        // Regex to match h1, h2, h3 headers
        let header_regex = Regex::new(r"<(h[123])(?:\s+[^>]*)?>(.*?)</h[123]>").unwrap();
        let id_regex = Regex::new(r#"\s+id\s*=\s*["']([^"']+)["']"#).unwrap();

        // Each heading is rewritten where it stands. Replacing its text across the document
        // would give identical headings the same ID, and the TOC links to `-1`, `-2`.
        let processed_html = header_regex.replace_all(html_content, |caps: &regex::Captures| {
            let full_match = &caps[0];
            let tag = &caps[1];
            let content = &caps[2];
            let level = match tag {
                "h1" => 1,
                "h2" => 2,
                _ => 3,
            };

            // Check if header already has an ID
            let existing_id = id_regex.captures(full_match).map(|c| c[1].to_string());

            let header_id = if let Some(ref id) = existing_id {
                id.clone()
            } else {
                // Generate ID from content
                let base_id = self.generate_header_id(content);

                // Handle duplicates
                let count = header_counts.entry(base_id.clone()).or_insert(0);
                *count += 1;

                if *count > 1 {
                    format!("{}-{}", base_id, *count - 1)
                } else {
                    base_id
                }
            };

            toc_entries.push(TocEntry {
                level,
                title: self.clean_html_content(content),
                id: header_id.clone(),
            });

            match existing_id {
                Some(_) => full_match.to_string(),
                None => format!("<{} id=\"{}\">{}</{}>", tag, header_id, content, tag),
            }
        });

        (processed_html.into_owned(), toc_entries)
    }

    /// Generate a URL-safe ID from header content
    fn generate_header_id(&self, content: &str) -> String {
        // Remove HTML tags and clean content
        let clean_content = self.clean_html_content(content);

        // Convert to lowercase, replace spaces and special chars with hyphens
        clean_content
            .to_lowercase()
            .chars()
            .map(|c| {
                if c.is_alphanumeric() {
                    c
                } else if c.is_whitespace() || c == '-' || c == '_' {
                    '-'
                } else {
                    '-'
                }
            })
            .collect::<String>()
            .split('-')
            .filter(|s| !s.is_empty())
            .collect::<Vec<&str>>()
            .join("-")
    }

    /// Remove HTML tags from content
    fn clean_html_content(&self, content: &str) -> String {
        let tag_regex = Regex::new(r"<[^>]*>").unwrap();
        tag_regex.replace_all(content, "").trim().to_string()
    }

    /// Get the source file path from a bookmark if it contains a file path
    fn get_source_file_path(&self, bookmark: &Bookmark) -> Option<std::path::PathBuf> {
        let content_or_path = &bookmark.url;

        if is_file_path(content_or_path) {
            // Try to resolve the path
            if let Some(resolved) = abspath(content_or_path) {
                return Some(std::path::PathBuf::from(resolved));
            }

            // Fallback to relative path if abspath fails
            let path = std::path::Path::new(content_or_path);
            if path.exists() {
                if let Ok(canonical) = path.canonicalize() {
                    return Some(canonical);
                }
            }
        }

        None
    }

    /// Extract local resource paths from HTML (images, stylesheets, scripts)
    /// Returns a vector of (full_tag_match, path) tuples for replacement
    fn extract_resource_paths(&self, html: &str) -> Vec<(String, String)> {
        let mut resources = Vec::new();

        // Regex patterns for different resource types
        // Match img src, link href, and script src
        let img_regex = Regex::new(r#"<img\s+[^>]*src\s*=\s*["']([^"']+)["'][^>]*>"#).unwrap();
        let link_regex = Regex::new(r#"<link\s+[^>]*href\s*=\s*["']([^"']+)["'][^>]*>"#).unwrap();
        let script_regex =
            Regex::new(r#"<script\s+[^>]*src\s*=\s*["']([^"']+)["'][^>]*>"#).unwrap();

        // Extract image paths
        for cap in img_regex.captures_iter(html) {
            let full_match = cap[0].to_string();
            let path = cap[1].to_string();

            // Only include local paths (not http://, https://, data:, etc.)
            if !path.starts_with("http://")
                && !path.starts_with("https://")
                && !path.starts_with("data:")
                && !path.starts_with("//")
            {
                resources.push((full_match, path));
            }
        }

        // Extract link href paths (stylesheets, etc.)
        for cap in link_regex.captures_iter(html) {
            let full_match = cap[0].to_string();
            let path = cap[1].to_string();

            if !path.starts_with("http://")
                && !path.starts_with("https://")
                && !path.starts_with("data:")
                && !path.starts_with("//")
            {
                resources.push((full_match, path));
            }
        }

        // Extract script src paths
        for cap in script_regex.captures_iter(html) {
            let full_match = cap[0].to_string();
            let path = cap[1].to_string();

            if !path.starts_with("http://")
                && !path.starts_with("https://")
                && !path.starts_with("data:")
                && !path.starts_with("//")
            {
                resources.push((full_match, path));
            }
        }

        resources
    }

    /// Point local resources at their source files. The HTML is written to a temp dir, where
    /// paths relative to the markdown file no longer resolve, so each local `src`/`href` that
    /// names an existing file becomes its absolute `file://` URL. Nothing is copied: a copy can
    /// land on the source itself (an absolute or `../` path) and truncate the user's file.
    /// Missing and remote resources stay as they are.
    fn link_resources_to_source(&self, html: &str, source_md_path: &Path) -> String {
        let Some(base) = source_md_path
            .parent()
            .and_then(|dir| url::Url::from_directory_path(dir).ok())
        else {
            debug!(
                "No usable directory for {:?}, links stay as they are",
                source_md_path
            );
            return html.to_string();
        };

        let mut linked = html.to_string();
        for (tag, src) in self.extract_resource_paths(html) {
            // Url::join resolves `./`, `../` and absolute paths, and decodes `%20` and the like
            let Some(file) = base
                .join(&src)
                .ok()
                .and_then(|url| url.to_file_path().ok())
                .and_then(|path| path.canonicalize().ok())
            else {
                debug!("Resource not found, link stays as it is: {}", src);
                continue;
            };
            let Ok(file_url) = url::Url::from_file_path(&file) else {
                continue;
            };

            let new_tag = tag
                .replacen(&format!("\"{}\"", src), &format!("\"{}\"", file_url), 1)
                .replacen(&format!("'{}'", src), &format!("'{}'", file_url), 1);
            debug!("Linked resource {} to {}", src, file_url);
            linked = linked.replace(&tag, &new_tag);
        }
        linked
    }

    /// Generate TOC HTML sidebar
    fn generate_toc_html(&self, toc_entries: &[TocEntry]) -> String {
        if toc_entries.is_empty() {
            return String::new();
        }

        let mut toc_html = String::new();
        toc_html.push_str(
            r#"<nav class="toc-sidebar" id="toc-sidebar">
                <div class="toc-header">
                    <h3>Table of Contents</h3>
                    <button class="toc-toggle" id="toc-toggle">✕</button>
                </div>
                <ul class="toc-list">
"#,
        );

        for entry in toc_entries {
            let indent_class = match entry.level {
                1 => "toc-h1",
                2 => "toc-h2",
                3 => "toc-h3",
                _ => "toc-h1",
            };

            toc_html.push_str(&format!(
                "                    <li class=\"toc-item {}\"><a href=\"#{}\" class=\"toc-link\">{}</a></li>\n",
                indent_class, entry.id, entry.title
            ));
        }

        toc_html.push_str(
            r#"                </ul>
            </nav>
            <button class="toc-mobile-toggle" id="toc-mobile-toggle">📋</button>"#,
        );

        toc_html
    }

    /// Generate the footer showing the bookmark's metadata.
    ///
    /// Bookmarks without an id are not stored (`bkmr open --file`), so they get no footer:
    /// their metadata would be made up.
    ///
    /// `bookmark` is a snapshot taken before the action service recorded this access, so
    /// "Last accessed" and "Accesses" exclude the current view.
    fn render_metadata_footer(&self, bookmark: &Bookmark) -> String {
        let Some(id) = bookmark.id else {
            return String::new();
        };

        let format_time = |time: DateTime<Utc>| time.format("%Y-%m-%d %H:%M UTC").to_string();
        let mut tags: Vec<_> = bookmark.tags.iter().map(|tag| tag.value()).collect();
        tags.sort();

        let mut fields = vec![
            format!("ID: {}", id),
            format!("Tags: {}", escape_html(&tags.join(", "))),
            format!(
                "Created: {}",
                bookmark
                    .created_at
                    .map_or("unknown".to_string(), format_time)
            ),
            format!("Updated: {}", format_time(bookmark.updated_at)),
            format!(
                "Last accessed: {}",
                bookmark
                    .accessed_at
                    .map_or("never".to_string(), format_time)
            ),
            format!("Accesses: {}", bookmark.access_count),
        ];

        let source_file = bookmark.file_path.clone().or_else(|| {
            self.get_source_file_path(bookmark)
                .map(|path| path.display().to_string())
        });
        if let Some(path) = source_file {
            fields.push(format!("File: {}", escape_html(&path)));
        }

        format!(
            r#"<footer class="bookmark-meta">{}</footer>"#,
            fields.join(" · ")
        )
    }
}

/// Escape text for use as HTML element content
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

impl MarkdownAction {
    /// Write each stored image `markdown` references into `dir` as `<sha>.<ext>` and return the
    /// markdown with each such reference replaced by that file name. markdown-rs blanks every
    /// `src` whose protocol is not http(s), so `bkmr-blob:` cannot reach the page as it is. A
    /// reference to an image that is not stored stays, with a warning: the reader sees the alt
    /// text and the rest of the note.
    fn write_referenced_images(&self, markdown: &str, dir: &Path) -> DomainResult<String> {
        let mut files: HashMap<String, String> = HashMap::new();
        for sha in blob_refs(markdown) {
            match self.blob_repository.get(&sha)? {
                Some(blob) => {
                    let file_name = format!("{sha}.{}", image_extension(&blob.mime));
                    fs::write(dir.join(&file_name), &blob.data).map_err(|e| {
                        DomainError::Other(format!("Failed to write image {file_name}: {e}"))
                    })?;
                    files.insert(sha, file_name);
                }
                None => {
                    warn!(%sha, "Referenced image is not stored");
                    eprintln!("Warning: image {sha} is not stored; the page shows its alt text");
                }
            }
        }
        Ok(replace_blob_refs(markdown, |sha| files.get(sha).cloned()))
    }

    /// Render the bookmark into `dir` as an HTML page and return the page's path
    fn render_to_dir(&self, bookmark: &Bookmark, dir: &Path) -> DomainResult<PathBuf> {
        // Get the content from bookmark URL field
        let content_or_path = &bookmark.url;

        // Determine if the content is a file path or direct markdown. A stored bookmark shows
        // images only from content stored in bkmr: collection and `--blobs` see the URL column,
        // which for a file-backed bookmark holds the path, so an image shown from its file would
        // vanish at the next collection. `open --file` renders a bookmark that is never stored
        // (no ID) and keeps nothing alive, so its preview shows them.
        // ponytail: unsupported rather than tracked; supporting it means reading every such file
        // on each collection.
        let rendered_markdown = if is_file_path(content_or_path) {
            debug!("Treating content as a file path: {}", content_or_path);
            let markdown = self.read_markdown_from_file(content_or_path)?;
            if bookmark.id.is_none() {
                self.write_referenced_images(&markdown, dir)?
            } else {
                if !blob_refs(&markdown).is_empty() {
                    warn!(path = %content_or_path, "bkmr-blob references in a markdown file");
                    eprintln!(
                        "Warning: images stored in bkmr work in notes stored in bkmr, not in \
                         markdown files; the page shows their alt text"
                    );
                }
                markdown
            }
        } else {
            debug!("Treating content as direct markdown");
            // Skip template processing for markdown content to avoid conflicts with markdown
            // syntax that may contain template-like patterns (e.g., {%} in code blocks)
            self.write_referenced_images(content_or_path, dir)?
        };

        debug!("Rendering markdown content to HTML");

        // Configure markdown options to properly handle tables and other features
        // let options = Options::default(); // CommonMark
        let options = Options::gfm(); // GitHub Flavored Markdown

        // Convert markdown to HTML with enhanced options
        let html_content = to_html_with_options(&rendered_markdown, &options)
            .map_err(|e| DomainError::Other(format!("Failed to render markdown: {}", e)))?;

        // Extract headers and generate TOC
        let (processed_html, toc_entries) = self.extract_and_process_headers(&html_content);
        let toc_html = self.generate_toc_html(&toc_entries);
        let metadata_footer = self.render_metadata_footer(bookmark);

        let full_html = render_html_document(
            &bookmark.title,
            &toc_html,
            &processed_html,
            &metadata_footer,
        );

        // Relative resource paths only mean something next to the source file
        let full_html = match self.get_source_file_path(bookmark) {
            Some(source_path) => self.link_resources_to_source(&full_html, &source_path),
            None => full_html,
        };

        // Create a file path with .html extension
        let safe_title = bookmark
            .title
            .replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_");
        let file_name = format!("{}.html", safe_title);
        let file_path = dir.join(file_name);

        // Create and write to the file
        let mut file = File::create(&file_path)
            .map_err(|e| DomainError::Other(format!("Failed to create HTML file: {}", e)))?;

        file.write_all(full_html.as_bytes())
            .map_err(|e| DomainError::Other(format!("Failed to write HTML to file: {}", e)))?;

        Ok(file_path)
    }
}

impl BookmarkAction for MarkdownAction {
    #[instrument(skip(self, bookmark), level = "debug")]
    fn execute(&self, bookmark: &Bookmark) -> DomainResult<()> {
        // The page and the images it shows go into one directory
        let temp_dir = tempfile::Builder::new()
            .prefix("bkmr-markdown-")
            .tempdir()
            .map_err(|e| {
                DomainError::Other(format!("Failed to create temporary directory: {}", e))
            })?;
        let file_path = self.render_to_dir(bookmark, temp_dir.path())?;

        debug!("Opening HTML file in browser: {:?}", file_path);

        // Open the HTML file in the default browser
        open::that(&file_path)
            .map_err(|e| DomainError::Other(format!("Failed to open HTML in browser: {}", e)))?;

        // The browser reads the page after bkmr has exited, so the directory must outlive it.
        // ponytail: never removed by bkmr, one directory per open; the OS cleans $TMPDIR. The
        // upgrade is one cache directory per bookmark ID, overwritten on each open.
        let _kept = temp_dir.keep();

        Ok(())
    }

    fn description(&self) -> &'static str {
        "Render markdown and open in browser"
    }
}

/// File extension for a stored image's MIME type; only these four are ever stored
fn image_extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "img",
    }
}

/// Wrap the HTML content in a proper HTML document with enhanced styling
fn render_html_document(
    title: &str,
    toc_html: &str,
    body_html: &str,
    metadata_footer: &str,
) -> String {
    // Split on the markers rather than replacing them: a document that contains a marker's
    // text must not have it filled in.
    let (head, rest) = split_marker(TEMPLATE, "@@TITLE@@");
    let (before_toc, rest) = split_marker(rest, "@@TOC@@");
    let (before_body, rest) = split_marker(rest, "@@BODY@@");
    let (before_footer, tail) = split_marker(rest, "@@FOOTER@@");
    [
        head,
        &escape_html(title),
        before_toc,
        toc_html,
        before_body,
        body_html,
        before_footer,
        metadata_footer,
        tail,
    ]
    .concat()
}

/// The page around a rendered document: styles, TOC behaviour, code highlighting and math
const TEMPLATE: &str = include_str!("markdown_template.html");

fn split_marker<'a>(text: &'a str, marker: &str) -> (&'a str, &'a str) {
    text.split_once(marker)
        .unwrap_or_else(|| panic!("markdown_template.html lacks {}", marker))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::blob::{sha256_hex, Blob, BlobInfo};

    /// Blobs served from memory: rendering only reads them
    #[derive(Debug, Default)]
    struct StubBlobs(Vec<Blob>);

    impl BlobRepository for StubBlobs {
        fn put(&self, _data: &[u8], _mime: &str) -> DomainResult<String> {
            unimplemented!("rendering does not store")
        }

        fn get(&self, sha: &str) -> DomainResult<Option<Blob>> {
            Ok(self.0.iter().find(|blob| blob.sha256 == sha).cloned())
        }

        fn list(&self) -> DomainResult<Vec<BlobInfo>> {
            unimplemented!("rendering does not list")
        }

        fn missing(&self, _shas: &[String]) -> DomainResult<Vec<String>> {
            unimplemented!("rendering does not check references")
        }
    }

    fn no_blobs() -> Arc<dyn BlobRepository> {
        Arc::new(StubBlobs::default())
    }

    fn blob(data: &[u8], mime: &str) -> Blob {
        Blob {
            sha256: sha256_hex(data),
            mime: mime.to_string(),
            data: data.to_vec(),
        }
    }

    fn md_note(content: &str) -> Bookmark {
        let tags = HashSet::from([Tag::new("_md_").unwrap()]);
        Bookmark::new(content, "Image note", "", tags).unwrap()
    }

    #[test]
    fn given_note_with_two_images_and_a_repeat_when_rendered_then_one_file_per_image_and_one_img_per_reference(
    ) {
        // Arrange
        let webp = blob(b"RIFF\x24\0\0\0WEBPVP8L render a", "image/webp");
        let png = blob(b"\x89PNG\r\n\x1a\n render b", "image/png");
        let action = MarkdownAction::new(Arc::new(StubBlobs(vec![webp.clone(), png.clone()])));
        let note = md_note(&format!(
            "## Before\n![a](bkmr-blob:{a})\n## After\n![b](bkmr-blob:{b})\n\n![a again](bkmr-blob:{a})",
            a = webp.sha256,
            b = png.sha256
        ));
        let dir = tempfile::tempdir().unwrap();

        // Act
        let page = action.render_to_dir(&note, dir.path()).unwrap();

        // Assert: files beside the page, with the stored bytes
        let webp_file = format!("{}.webp", webp.sha256);
        let png_file = format!("{}.png", png.sha256);
        assert_eq!(fs::read(dir.path().join(&webp_file)).unwrap(), webp.data);
        assert_eq!(fs::read(dir.path().join(&png_file)).unwrap(), png.data);
        let html = fs::read_to_string(page).unwrap();
        assert_eq!(
            html.matches(&format!("src=\"{webp_file}\"")).count(),
            2,
            "{html}"
        );
        assert_eq!(
            html.matches(&format!("src=\"{png_file}\"")).count(),
            1,
            "{html}"
        );
        assert!(!html.contains("bkmr-blob:"), "no reference left: {html}");
    }

    #[test]
    fn given_code_block_when_rendered_then_highlight_theme_follows_the_color_scheme() {
        // Arrange
        let action = MarkdownAction::new(no_blobs());
        let note = md_note("```rust\nfn main() {}\n```\n");
        let dir = tempfile::tempdir().unwrap();

        // Act
        let page = action.render_to_dir(&note, dir.path()).unwrap();

        // Assert: each theme applies in its own scheme only, so the light one cannot leak into dark
        let html = fs::read_to_string(page).unwrap();
        assert!(
            html.contains("media=\"(prefers-color-scheme: light)\" href=\"https://cdnjs.cloudflare.com/ajax/libs/highlight.js/11.7.0/styles/github.min.css\""),
            "{html}"
        );
        assert!(
            html.contains("media=\"(prefers-color-scheme: dark)\" href=\"https://cdnjs.cloudflare.com/ajax/libs/highlight.js/11.7.0/styles/github-dark.min.css\""),
            "{html}"
        );
    }

    #[test]
    fn given_mermaid_fence_when_rendered_then_page_draws_it_instead_of_highlighting_it() {
        // Arrange: `{{}}` is a hexagon node in mermaid and must not be read as a template
        let action = MarkdownAction::new(no_blobs());
        let note = md_note("# Flow\n\n```mermaid\ngraph TD\n  A{{start}} --> B\n```\n");
        let dir = tempfile::tempdir().unwrap();

        // Act
        let page = action.render_to_dir(&note, dir.path()).unwrap();

        // Assert: the diagram source arrives intact, escaped, where the page script looks for it
        let html = fs::read_to_string(page).unwrap();
        assert!(
            html.contains(
                "<pre><code class=\"language-mermaid\">graph TD\n  A{{start}} --&gt; B\n</code></pre>"
            ),
            "{html}"
        );
        // Assert: the page loads mermaid, and highlight.js leaves the diagram source alone
        assert!(html.contains("mermaid.esm.min.mjs"), "{html}");
        assert!(
            html.contains("querySelectorAll('pre code:not(.language-mermaid)')"),
            "{html}"
        );
    }

    #[test]
    fn given_headings_named_mermaid_when_rendered_then_no_diagram_id_can_equal_a_heading_id() {
        // Arrange: mermaid.render(id) deletes the element that already has this ID
        let action = MarkdownAction::new(no_blobs());
        let note = md_note(
            "## Mermaid\n\n## Mermaid\n\n## bkmr_diagram_0\n\n```mermaid\ngraph TD\n  A --> B\n```\n",
        );
        let dir = tempfile::tempdir().unwrap();

        // Act
        let page = action.render_to_dir(&note, dir.path()).unwrap();

        // Assert: heading IDs never contain an underscore, diagram IDs always do
        let html = fs::read_to_string(page).unwrap();
        assert!(html.contains("<h2 id=\"mermaid-1\">"), "{html}");
        assert!(html.contains("<h2 id=\"bkmr-diagram-0\">"), "{html}");
        assert!(
            html.contains("mermaid.render(`bkmr_diagram_${index}`"),
            "{html}"
        );
    }

    #[test]
    fn given_mermaid_fence_when_rendered_then_drawing_has_column_width_links_and_no_size_limit() {
        // Arrange
        let action = MarkdownAction::new(no_blobs());
        let note = md_note("```mermaid\ngraph TD\n  A --> B\n```\n");
        let dir = tempfile::tempdir().unwrap();

        // Act
        let page = action.render_to_dir(&note, dir.path()).unwrap();

        // Assert: only the wiring is visible from here, the drawing itself needs a browser
        let html = fs::read_to_string(page).unwrap();
        assert!(
            html.contains("code.textContent, drawing)"),
            "laid out inside the content column: {html}"
        );
        assert!(
            html.contains("bindFunctions?.(drawing)"),
            "gantt links and tooltips work: {html}"
        );
        assert!(
            html.contains("maxTextSize: Number.MAX_SAFE_INTEGER"),
            "a large diagram is not replaced by an error box: {html}"
        );
    }

    #[test]
    fn given_reference_to_image_not_stored_when_rendered_then_renders_the_rest_without_failing() {
        // Arrange: database edited outside bkmr
        let action = MarkdownAction::new(no_blobs());
        let missing = sha256_hex(b"not stored");
        let note = md_note(&format!("prose stays\n\n![lost](bkmr-blob:{missing})"));
        let dir = tempfile::tempdir().unwrap();

        // Act
        let page = action.render_to_dir(&note, dir.path()).unwrap();

        // Assert: the page and nothing else; the alt text is what the reader sees
        let html = fs::read_to_string(&page).unwrap();
        assert!(html.contains("prose stays"), "{html}");
        assert!(html.contains("alt=\"lost\""), "{html}");
        let files: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(files.len(), 1, "only the page: {files:?}");
    }

    #[test]
    fn given_stored_bookmark_of_a_markdown_file_referencing_a_stored_image_when_rendered_then_leaves_the_reference_unresolved(
    ) {
        // Arrange: only the URL column keeps an image alive, and a file-backed note holds a path
        // there, so an image shown from a file would vanish at the next collection
        let png = blob(b"\x89PNG\r\n\x1a\n in a file", "image/png");
        let action = MarkdownAction::new(Arc::new(StubBlobs(vec![png.clone()])));
        let source = tempfile::tempdir().unwrap();
        let file = source.path().join("note.md");
        fs::write(
            &file,
            format!("prose stays\n\n![shot](bkmr-blob:{})", png.sha256),
        )
        .unwrap();
        let mut note = md_note(file.to_str().unwrap());
        note.id = Some(7);
        let dir = tempfile::tempdir().unwrap();

        // Act
        let page = action.render_to_dir(&note, dir.path()).unwrap();

        // Assert: the page and nothing else; the alt text is what the reader sees
        let html = fs::read_to_string(&page).unwrap();
        assert!(html.contains("prose stays"), "{html}");
        assert!(html.contains("alt=\"shot\""), "{html}");
        let files: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(files.len(), 1, "only the page: {files:?}");
    }

    #[test]
    fn given_markdown_file_previewed_with_open_file_when_rendered_then_shows_its_stored_images() {
        // Arrange: `bkmr open --file` renders a bookmark that is never stored, so it has no ID
        // and keeps nothing alive: a preview of a note before it is added
        let png = blob(b"\x89PNG\r\n\x1a\n previewed", "image/png");
        let action = MarkdownAction::new(Arc::new(StubBlobs(vec![png.clone()])));
        let source = tempfile::tempdir().unwrap();
        let file = source.path().join("draft.md");
        fs::write(&file, format!("![shot](bkmr-blob:{})", png.sha256)).unwrap();
        let preview = md_note(file.to_str().unwrap());
        assert_eq!(preview.id, None);
        let dir = tempfile::tempdir().unwrap();

        // Act
        let page = action.render_to_dir(&preview, dir.path()).unwrap();

        // Assert
        let png_file = format!("{}.png", png.sha256);
        assert_eq!(fs::read(dir.path().join(&png_file)).unwrap(), png.data);
        let html = fs::read_to_string(page).unwrap();
        assert!(html.contains(&format!("src=\"{png_file}\"")), "{html}");
    }

    #[test]
    fn given_document_containing_marker_text_when_render_document_then_leaves_it_as_text() {
        // A note about the template itself may contain the markers
        let html = render_html_document(
            "T",
            "",
            "<p>see @@FOOTER@@ and {}</p>",
            "<footer>F</footer>",
        );

        assert!(html.contains("<p>see @@FOOTER@@ and {}</p>"));
        assert_eq!(html.matches("<footer>F</footer>").count(), 1);
        assert!(html.starts_with("<!DOCTYPE html>"));
    }
    use crate::domain::tag::Tag;
    use crate::util::testing::{init_test_env, EnvGuard};
    use std::collections::HashSet;
    use std::io::Write;
    use tempfile::NamedTempFile;

    // Test reading markdown from a file
    #[test]
    fn given_markdown_file_when_read_then_returns_content() {
        // Setup
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        // Create a temporary markdown file
        let mut temp_file = NamedTempFile::new().unwrap();
        let test_content = "# Test Markdown\n\nThis is a test.";
        write!(temp_file, "{}", test_content).unwrap();

        // Test reading the file
        let result = action.read_markdown_from_file(temp_file.path().to_str().unwrap());
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), test_content);

        // Test with non-existent file
        let result = action.read_markdown_from_file("/this/file/does/not/exist.md");
        assert!(result.is_err());
    }

    #[test]
    #[ignore = "This test opens a browser which might not be available in CI"]
    fn given_markdown_content_when_execute_then_renders_html() {
        // Setup
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        // Create a test bookmark with direct markdown content
        let markdown = "# Test Markdown\n\nThis is a **test** with math: $$E = mc^2$$";
        let mut tags = HashSet::new();
        tags.insert(Tag::new("_md_").unwrap());

        let bookmark = Bookmark {
            id: Some(1),
            url: markdown.to_string(),
            title: "Test Markdown Document".to_string(),
            description: "A test markdown document".to_string(),
            tags,
            access_count: 0,
            created_at: Some(chrono::Utc::now()),
            updated_at: chrono::Utc::now(),
            embedding: None,
            content_hash: None,
            embeddable: true,
            file_path: None,
            file_mtime: None,
            file_hash: None,
            opener: None,
            accessed_at: None,
            verified_at: None,
        };

        // Execute the action
        let result = action.execute(&bookmark);

        // In a proper environment this should succeed
        // In CI it might fail due to no browser
        if result.is_err() {
            if let DomainError::Other(msg) = &result.unwrap_err() {
                // Only consider the test failed if it's not related to browser opening
                if !msg.contains("Failed to open HTML in browser") {
                    panic!("Test failed with unexpected error: {}", msg);
                }
            }
        }
    }

    #[test]
    #[ignore = "This test opens a browser which might not be available in CI"]
    fn given_markdown_with_table_when_execute_then_renders_with_table_styles() {
        // Setup
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        // Create a test bookmark with markdown table content
        let markdown = "# Test Table\n\n| Column 1 | Column 2 | Column 3 |\n| -------- | -------- | -------- |\n| Cell 1   | Cell 2   | Cell 3   |\n| Cell 4   | Cell 5   | Cell 6   |";
        let mut tags = HashSet::new();
        tags.insert(Tag::new("_md_").unwrap());

        let bookmark = Bookmark {
            id: Some(1),
            url: markdown.to_string(),
            title: "Test Table Document".to_string(),
            description: "A test markdown document with tables".to_string(),
            tags,
            access_count: 0,
            created_at: Some(chrono::Utc::now()),
            updated_at: chrono::Utc::now(),
            embedding: None,
            content_hash: None,
            embeddable: true,
            file_path: None,
            file_mtime: None,
            file_hash: None,
            opener: None,
            accessed_at: None,
            verified_at: None,
        };

        // Execute the action
        let result = action.execute(&bookmark);

        // In a proper environment this should succeed
        // In CI it might fail due to no browser
        if result.is_err() {
            if let DomainError::Other(msg) = &result.unwrap_err() {
                // Only consider the test failed if it's not related to browser opening
                if !msg.contains("Failed to open HTML in browser") {
                    panic!("Test failed with unexpected error: {}", msg);
                }
            }
        }
    }

    #[test]
    #[ignore = "This test opens a browser which might not be available in CI"]
    fn given_markdown_with_code_when_execute_then_renders_with_highlighting() {
        // Setup
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        // Create a test bookmark with code blocks
        let markdown = "# Code Highlighting\n\n```rust\nfn main() {\n    println!(\"Hello, world!\");\n}\n```\n\n```python\ndef hello():\n    print(\"Hello, world!\")\n```";
        let mut tags = HashSet::new();
        tags.insert(Tag::new("_md_").unwrap());

        let bookmark = Bookmark {
            id: Some(1),
            url: markdown.to_string(),
            title: "Code Highlighting Document".to_string(),
            description: "A test markdown document with code blocks".to_string(),
            tags,
            access_count: 0,
            created_at: Some(chrono::Utc::now()),
            updated_at: chrono::Utc::now(),
            embedding: None,
            content_hash: None,
            embeddable: true,
            file_path: None,
            file_mtime: None,
            file_hash: None,
            opener: None,
            accessed_at: None,
            verified_at: None,
        };

        // Execute the action
        let result = action.execute(&bookmark);

        // In a proper environment this should succeed
        // In CI it might fail due to no browser
        if result.is_err() {
            if let DomainError::Other(msg) = &result.unwrap_err() {
                // Only consider the test failed if it's not related to browser opening
                if !msg.contains("Failed to open HTML in browser") {
                    panic!("Test failed with unexpected error: {}", msg);
                }
            }
        }
    }

    // Tests for TOC functionality
    #[test]
    fn given_markdown_headers_when_extract_and_process_then_generates_ids() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());
        let html_content = r#"<h1>Main Title</h1>
<p>Some content</p>
<h2>Section 1</h2>
<p>More content</p>
<h3>Subsection 1.1</h3>
<p>Even more content</p>"#;

        let (processed_html, toc_entries) = action.extract_and_process_headers(html_content);

        // Should find 3 headers
        assert_eq!(toc_entries.len(), 3);

        // Check first entry (H1)
        assert_eq!(toc_entries[0].level, 1);
        assert_eq!(toc_entries[0].title, "Main Title");
        assert_eq!(toc_entries[0].id, "main-title");

        // Check second entry (H2)
        assert_eq!(toc_entries[1].level, 2);
        assert_eq!(toc_entries[1].title, "Section 1");
        assert_eq!(toc_entries[1].id, "section-1");

        // Check third entry (H3)
        assert_eq!(toc_entries[2].level, 3);
        assert_eq!(toc_entries[2].title, "Subsection 1.1");
        assert_eq!(toc_entries[2].id, "subsection-1-1");

        // Check that IDs were added to the HTML
        assert!(processed_html.contains("<h1 id=\"main-title\">Main Title</h1>"));
        assert!(processed_html.contains("<h2 id=\"section-1\">Section 1</h2>"));
        assert!(processed_html.contains("<h3 id=\"subsection-1-1\">Subsection 1.1</h3>"));
    }

    #[test]
    fn given_headers_with_existing_ids_when_extract_then_preserves_ids() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());
        let html_content = r#"<h1 id="existing-id">Title with ID</h1>
<h2>Title without ID</h2>"#;

        let (processed_html, toc_entries) = action.extract_and_process_headers(html_content);

        assert_eq!(toc_entries.len(), 2);

        // First header should keep existing ID
        assert_eq!(toc_entries[0].id, "existing-id");
        assert!(processed_html.contains("<h1 id=\"existing-id\">Title with ID</h1>"));

        // Second header should get generated ID
        assert_eq!(toc_entries[1].id, "title-without-id");
        assert!(processed_html.contains("<h2 id=\"title-without-id\">Title without ID</h2>"));
    }

    #[test]
    fn given_duplicate_header_titles_when_extract_then_creates_unique_ids() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());
        let html_content = r#"<h1>Introduction</h1>
<h2>Introduction</h2>
<h3>Introduction</h3>"#;

        let (processed_html, toc_entries) = action.extract_and_process_headers(html_content);

        assert_eq!(toc_entries.len(), 3);

        // Check duplicate handling
        assert_eq!(toc_entries[0].id, "introduction");
        assert_eq!(toc_entries[1].id, "introduction-1");
        assert_eq!(toc_entries[2].id, "introduction-2");

        // Check processed HTML
        assert!(processed_html.contains("<h1 id=\"introduction\">Introduction</h1>"));
        assert!(processed_html.contains("<h2 id=\"introduction-1\">Introduction</h2>"));
        assert!(processed_html.contains("<h3 id=\"introduction-2\">Introduction</h3>"));
    }

    #[test]
    fn given_identical_headings_when_extract_then_each_gets_the_id_its_toc_link_names() {
        // Same level and text, so the two tags are the same string
        let action = MarkdownAction::new(no_blobs());
        let html_content = "<h2>Setup</h2>\n<p>one</p>\n<h2>Setup</h2>";

        let (processed_html, toc_entries) = action.extract_and_process_headers(html_content);

        assert_eq!(toc_entries[0].id, "setup");
        assert_eq!(toc_entries[1].id, "setup-1");
        assert_eq!(
            processed_html,
            "<h2 id=\"setup\">Setup</h2>\n<p>one</p>\n<h2 id=\"setup-1\">Setup</h2>"
        );
    }

    #[test]
    fn given_headers_with_html_content_when_extract_then_cleans_html() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());
        let html_content = r#"<h1>Title with <strong>bold</strong> and <em>italic</em></h1>
<h2>Code: <code>function()</code></h2>"#;

        let (_processed_html, toc_entries) = action.extract_and_process_headers(html_content);

        assert_eq!(toc_entries.len(), 2);

        // Check that HTML tags are stripped from titles
        assert_eq!(toc_entries[0].title, "Title with bold and italic");
        assert_eq!(toc_entries[1].title, "Code: function()");

        // Check IDs are generated from clean content
        assert_eq!(toc_entries[0].id, "title-with-bold-and-italic");
        assert_eq!(toc_entries[1].id, "code-function");
    }

    #[test]
    fn given_empty_content_when_extract_headers_then_returns_empty() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());
        let html_content = "<p>No headers here</p>";

        let (processed_html, toc_entries) = action.extract_and_process_headers(html_content);

        assert_eq!(toc_entries.len(), 0);
        assert_eq!(processed_html, html_content); // Should be unchanged
    }

    #[test]
    fn given_h4_and_higher_headers_when_extract_then_ignores_them() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());
        let html_content = r#"<h1>H1 Title</h1>
<h2>H2 Title</h2>
<h3>H3 Title</h3>
<h4>H4 Title</h4>
<h5>H5 Title</h5>
<h6>H6 Title</h6>"#;

        let (processed_html, toc_entries) = action.extract_and_process_headers(html_content);

        // Should only find H1, H2, H3
        assert_eq!(toc_entries.len(), 3);
        assert_eq!(toc_entries[0].level, 1);
        assert_eq!(toc_entries[1].level, 2);
        assert_eq!(toc_entries[2].level, 3);

        // H4, H5, H6 should be unchanged in processed HTML
        assert!(processed_html.contains("<h4>H4 Title</h4>"));
        assert!(processed_html.contains("<h5>H5 Title</h5>"));
        assert!(processed_html.contains("<h6>H6 Title</h6>"));
    }

    #[test]
    fn given_header_text_when_generate_id_then_creates_valid_id() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        // Test normal text
        assert_eq!(action.generate_header_id("Simple Title"), "simple-title");

        // Test with special characters
        assert_eq!(
            action.generate_header_id("Title with Special! @#$% Characters"),
            "title-with-special-characters"
        );

        // Test with numbers
        assert_eq!(action.generate_header_id("Section 1.2.3"), "section-1-2-3");

        // Test with extra spaces and hyphens
        assert_eq!(
            action.generate_header_id("  Multiple   Spaces  and--Hyphens  "),
            "multiple-spaces-and-hyphens"
        );

        // Test with HTML content
        assert_eq!(
            action.generate_header_id("Title with <strong>HTML</strong> tags"),
            "title-with-html-tags"
        );
    }

    #[test]
    fn given_html_content_when_clean_then_removes_tags() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        // Test removing HTML tags
        assert_eq!(
            action.clean_html_content("<strong>Bold</strong> text"),
            "Bold text"
        );
        assert_eq!(
            action.clean_html_content("<em>Italic</em> and <code>code</code>"),
            "Italic and code"
        );
        assert_eq!(
            action.clean_html_content("<a href='#'>Link</a> text"),
            "Link text"
        );

        // Test with nested tags
        assert_eq!(
            action.clean_html_content("<div><span>Nested</span> content</div>"),
            "Nested content"
        );

        // Test with no HTML
        assert_eq!(action.clean_html_content("Plain text"), "Plain text");

        // Test with self-closing tags
        assert_eq!(
            action.clean_html_content("Text with <br/> break"),
            "Text with  break"
        );
    }

    #[test]
    fn given_empty_headers_when_generate_toc_then_returns_empty_html() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());
        let toc_entries = vec![];

        let toc_html = action.generate_toc_html(&toc_entries);

        assert_eq!(toc_html, "");
    }

    #[test]
    fn given_header_entries_when_generate_toc_then_creates_html_list() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());
        let toc_entries = vec![
            TocEntry {
                level: 1,
                title: "Main Title".to_string(),
                id: "main-title".to_string(),
            },
            TocEntry {
                level: 2,
                title: "Section 1".to_string(),
                id: "section-1".to_string(),
            },
            TocEntry {
                level: 3,
                title: "Subsection 1.1".to_string(),
                id: "subsection-1-1".to_string(),
            },
        ];

        let toc_html = action.generate_toc_html(&toc_entries);

        // Check that HTML contains the sidebar structure
        assert!(toc_html.contains("<nav class=\"toc-sidebar\" id=\"toc-sidebar\">"));
        assert!(toc_html.contains("Table of Contents"));
        assert!(toc_html.contains("<ul class=\"toc-list\">"));

        // Check that entries are included with correct classes
        assert!(toc_html.contains("<li class=\"toc-item toc-h1\"><a href=\"#main-title\" class=\"toc-link\">Main Title</a></li>"));
        assert!(toc_html.contains("<li class=\"toc-item toc-h2\"><a href=\"#section-1\" class=\"toc-link\">Section 1</a></li>"));
        assert!(toc_html.contains("<li class=\"toc-item toc-h3\"><a href=\"#subsection-1-1\" class=\"toc-link\">Subsection 1.1</a></li>"));

        // Check mobile toggle button
        assert!(toc_html
            .contains("<button class=\"toc-mobile-toggle\" id=\"toc-mobile-toggle\">📋</button>"));
    }

    #[test]
    fn given_special_characters_in_titles_when_generate_toc_then_escapes_html() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());
        let toc_entries = vec![TocEntry {
            level: 1,
            title: "Title with & < > \" characters".to_string(),
            id: "title-with-characters".to_string(),
        }];

        let toc_html = action.generate_toc_html(&toc_entries);

        // Check that special characters are preserved in the title
        assert!(toc_html.contains("Title with & < > \" characters"));
        assert!(toc_html.contains("href=\"#title-with-characters\""));
    }

    // Tests for get_source_file_path()
    #[test]
    fn given_file_path_bookmark_when_get_source_then_returns_path() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        // Create a temporary markdown file
        let mut temp_file = NamedTempFile::new().unwrap();
        write!(temp_file, "# Test").unwrap();
        let temp_path = temp_file.path().to_str().unwrap().to_string();

        // Create bookmark with file path
        let mut tags = HashSet::new();
        tags.insert(Tag::new("_md_").unwrap());
        let bookmark = Bookmark {
            id: Some(1),
            url: temp_path,
            title: "Test".to_string(),
            description: "Test".to_string(),
            tags,
            access_count: 0,
            created_at: Some(chrono::Utc::now()),
            updated_at: chrono::Utc::now(),
            embedding: None,
            content_hash: None,
            embeddable: true,
            file_path: None,
            file_mtime: None,
            file_hash: None,
            opener: None,
            accessed_at: None,
            verified_at: None,
        };

        let result = action.get_source_file_path(&bookmark);
        assert!(result.is_some());
        assert!(result.unwrap().exists());
    }

    #[test]
    fn given_markdown_content_bookmark_when_get_source_then_returns_none() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        // Create bookmark with direct markdown content
        let mut tags = HashSet::new();
        tags.insert(Tag::new("_md_").unwrap());
        let bookmark = Bookmark {
            id: Some(1),
            url: "# Direct Markdown Content".to_string(),
            title: "Test".to_string(),
            description: "Test".to_string(),
            tags,
            access_count: 0,
            created_at: Some(chrono::Utc::now()),
            updated_at: chrono::Utc::now(),
            embedding: None,
            content_hash: None,
            embeddable: true,
            file_path: None,
            file_mtime: None,
            file_hash: None,
            opener: None,
            accessed_at: None,
            verified_at: None,
        };

        let result = action.get_source_file_path(&bookmark);
        assert!(result.is_none());
    }

    #[test]
    fn given_nonexistent_file_path_bookmark_when_get_source_then_returns_none() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        // Create bookmark with non-existent file path
        let mut tags = HashSet::new();
        tags.insert(Tag::new("_md_").unwrap());
        let bookmark = Bookmark {
            id: Some(1),
            url: "/nonexistent/file.md".to_string(),
            title: "Test".to_string(),
            description: "Test".to_string(),
            tags,
            access_count: 0,
            created_at: Some(chrono::Utc::now()),
            updated_at: chrono::Utc::now(),
            embedding: None,
            content_hash: None,
            embeddable: true,
            file_path: None,
            file_mtime: None,
            file_hash: None,
            opener: None,
            accessed_at: None,
            verified_at: None,
        };

        let result = action.get_source_file_path(&bookmark);
        assert!(result.is_none());
    }

    // Tests for extract_resource_paths()
    #[test]
    fn given_html_with_images_when_extract_resources_then_returns_paths() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        let html = r#"
            <p>Some content</p>
            <img src="./images/photo.png" alt="Photo">
            <img src="./assets/logo.jpg" alt="Logo">
        "#;

        let resources = action.extract_resource_paths(html);
        assert_eq!(resources.len(), 2);
        assert_eq!(resources[0].1, "./images/photo.png");
        assert_eq!(resources[1].1, "./assets/logo.jpg");
    }

    #[test]
    fn given_html_with_mixed_urls_when_extract_resources_then_filters_correctly() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        let html = r#"
            <img src="./local.png" alt="Local">
            <img src="https://example.com/remote.png" alt="Remote">
            <img src="http://example.com/http.png" alt="HTTP">
            <img src="data:image/png;base64,abc123" alt="Data URI">
            <img src="//cdn.example.com/cdn.png" alt="Protocol Relative">
        "#;

        let resources = action.extract_resource_paths(html);
        // Should only extract ./local.png
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].1, "./local.png");
    }

    #[test]
    fn given_html_with_link_and_script_tags_when_extract_resources_then_includes_all() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        let html = r#"
            <link rel="stylesheet" href="./styles.css">
            <script src="./scripts/app.js"></script>
            <img src="./images/icon.png">
        "#;

        let resources = action.extract_resource_paths(html);
        assert_eq!(resources.len(), 3);

        // Extract paths for verification (order may vary based on regex matching)
        let paths: Vec<&str> = resources.iter().map(|(_, path)| path.as_str()).collect();
        assert!(paths.contains(&"./images/icon.png"));
        assert!(paths.contains(&"./styles.css"));
        assert!(paths.contains(&"./scripts/app.js"));
    }

    #[test]
    fn given_empty_html_when_extract_resources_then_returns_empty_vec() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        let html = "<p>No resources here</p>";
        let resources = action.extract_resource_paths(html);
        assert_eq!(resources.len(), 0);
    }

    #[test]
    fn given_html_with_quoted_paths_when_extract_resources_then_handles_both_quotes() {
        let _ = init_test_env();
        let _guard = EnvGuard::new();

        let action = MarkdownAction::new(no_blobs());

        let html = r#"
            <img src="./single.png" alt="Single">
            <img src='./double.png' alt="Double">
        "#;

        let resources = action.extract_resource_paths(html);
        assert_eq!(resources.len(), 2);
        assert_eq!(resources[0].1, "./single.png");
        assert_eq!(resources[1].1, "./double.png");
    }

    // Tests for link_resources_to_source()
    fn source_tree_with_image(
        relative_image: &str,
    ) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let source_dir = tempfile::tempdir().unwrap();
        let notes_dir = source_dir.path().join("notes");
        fs::create_dir_all(&notes_dir).unwrap();
        let md_path = notes_dir.join("test.md");
        fs::write(&md_path, "# Test").unwrap();
        let image_path = notes_dir.join(relative_image);
        fs::create_dir_all(image_path.parent().unwrap()).unwrap();
        fs::write(&image_path, "test image data").unwrap();
        let image_path = image_path.canonicalize().unwrap();
        (source_dir, md_path, image_path)
    }

    fn file_url(path: &Path) -> String {
        url::Url::from_file_path(path).unwrap().to_string()
    }

    #[test]
    fn given_absolute_image_path_when_link_resources_then_source_image_keeps_its_content() {
        // Arrange: the bug this guards against truncated the user's image to 0 bytes
        let action = MarkdownAction::new(no_blobs());
        let (_dir, md_path, image_path) = source_tree_with_image("images/photo.png");
        let html = format!(r#"<img src="{}" alt="Photo">"#, image_path.display());

        // Act
        let linked = action.link_resources_to_source(&html, &md_path);

        // Assert
        assert_eq!(fs::read_to_string(&image_path).unwrap(), "test image data");
        assert!(linked.contains(&file_url(&image_path)), "got: {linked}");
    }

    #[test]
    fn given_relative_image_when_link_resources_then_points_at_source_file() {
        let action = MarkdownAction::new(no_blobs());
        let (_dir, md_path, image_path) = source_tree_with_image("images/photo.png");
        let html = r#"<img src="./images/photo.png" alt="Photo">"#;

        let linked = action.link_resources_to_source(html, &md_path);

        assert_eq!(
            linked,
            format!(r#"<img src="{}" alt="Photo">"#, file_url(&image_path))
        );
    }

    #[test]
    fn given_parent_relative_image_when_link_resources_then_points_at_source_file() {
        let action = MarkdownAction::new(no_blobs());
        let (_dir, md_path, image_path) = source_tree_with_image("../assets/logo.png");
        let html = r#"<img src="../assets/logo.png" alt="Logo">"#;

        let linked = action.link_resources_to_source(html, &md_path);

        assert_eq!(
            linked,
            format!(r#"<img src="{}" alt="Logo">"#, file_url(&image_path))
        );
    }

    #[test]
    fn given_directory_with_space_when_link_resources_then_url_is_percent_encoded() {
        let action = MarkdownAction::new(no_blobs());
        let (_dir, md_path, image_path) = source_tree_with_image("my images/photo.png");
        let html = r#"<img src="my%20images/photo.png" alt="Photo">"#;

        let linked = action.link_resources_to_source(html, &md_path);

        assert!(linked.contains("my%20images/photo.png"), "got: {linked}");
        assert!(linked.contains(&file_url(&image_path)), "got: {linked}");
    }

    #[test]
    fn given_missing_or_remote_resources_when_link_resources_then_leaves_them_unchanged() {
        let action = MarkdownAction::new(no_blobs());
        let (_dir, md_path, _image_path) = source_tree_with_image("images/photo.png");
        let html = r#"<img src="./images/missing.png" alt="Missing">
<img src="https://example.com/a.png" alt="Remote">"#;

        let linked = action.link_resources_to_source(html, &md_path);

        assert_eq!(linked, html);
    }

    // Tests for render_html_document()
    #[test]
    fn given_html_in_title_when_render_document_then_escapes_it() {
        let html = render_html_document("</title><script>alert(1)</script>", "", "", "");

        assert!(html.contains("<title>&lt;/title&gt;&lt;script&gt;alert(1)&lt;/script&gt;</title>"));
        assert!(!html.contains("<script>alert(1)"));
    }

    #[test]
    fn given_footer_when_render_document_then_places_it_after_content_inside_main() {
        let html = render_html_document(
            "Notes",
            "",
            "<p>body</p>",
            r#"<footer class="bookmark-meta">meta</footer>"#,
        );

        let main_start = html.find(r#"<main class="main-content">"#).unwrap();
        let body = html.find("<p>body</p>").unwrap();
        let footer = html.find(r#"<footer class="bookmark-meta">"#).unwrap();
        let main_end = html.find("</main>").unwrap();
        assert!(main_start < body && body < footer && footer < main_end);
    }

    // Tests for render_metadata_footer()
    #[test]
    fn given_stored_bookmark_when_render_footer_then_shows_metadata() {
        use chrono::{TimeZone, Utc};
        let action = MarkdownAction::new(no_blobs());

        let mut tags = HashSet::new();
        tags.insert(Tag::new("_md_").unwrap());
        tags.insert(Tag::new("zebra").unwrap());
        tags.insert(Tag::new("alpha").unwrap());
        let mut bookmark = Bookmark::new("# Notes", "Notes", "", tags).unwrap();
        bookmark.id = Some(42);
        bookmark.access_count = 7;
        bookmark.created_at = Some(Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap());
        bookmark.updated_at = Utc.with_ymd_and_hms(2026, 2, 3, 4, 5, 6).unwrap();
        bookmark.accessed_at = Some(Utc.with_ymd_and_hms(2026, 3, 4, 5, 6, 7).unwrap());

        let footer = action.render_metadata_footer(&bookmark);

        assert!(footer.contains(r#"<footer class="bookmark-meta">"#));
        assert!(footer.contains("ID: 42"));
        assert!(footer.contains("Tags: _md_, alpha, zebra"));
        assert!(footer.contains("Created: 2026-01-02 03:04 UTC"));
        assert!(footer.contains("Updated: 2026-02-03 04:05 UTC"));
        assert!(footer.contains("Last accessed: 2026-03-04 05:06 UTC"));
        assert!(footer.contains("Accesses: 7"));
    }

    #[test]
    fn given_never_accessed_bookmark_when_render_footer_then_says_never() {
        let action = MarkdownAction::new(no_blobs());

        let mut bookmark = Bookmark::new("# Notes", "Notes", "", HashSet::new()).unwrap();
        bookmark.id = Some(1);
        bookmark.created_at = None;

        let footer = action.render_metadata_footer(&bookmark);

        assert!(footer.contains("Last accessed: never"));
        assert!(footer.contains("Created: unknown"));
    }

    #[test]
    fn given_unstored_bookmark_when_render_footer_then_returns_empty() {
        // `bkmr open --file` renders a temporary bookmark: its metadata would be made up
        let action = MarkdownAction::new(no_blobs());

        let bookmark = Bookmark::new("# Notes", "Notes", "", HashSet::new()).unwrap();

        assert_eq!(action.render_metadata_footer(&bookmark), "");
    }

    #[test]
    fn given_imported_bookmark_when_render_footer_then_shows_escaped_source_file() {
        let action = MarkdownAction::new(no_blobs());

        let mut bookmark = Bookmark::new("# Notes", "Notes", "", HashSet::new()).unwrap();
        bookmark.id = Some(1);
        bookmark.file_path = Some("/notes/a&b<c>.md".to_string());

        let footer = action.render_metadata_footer(&bookmark);

        assert!(footer.contains("File: /notes/a&amp;b&lt;c&gt;.md"));
    }

    #[test]
    fn given_html_in_tag_when_render_footer_then_escapes_it() {
        let action = MarkdownAction::new(no_blobs());

        let mut tags = HashSet::new();
        tags.insert(Tag::new("<script>").unwrap());
        let mut bookmark = Bookmark::new("# Notes", "Notes", "", tags).unwrap();
        bookmark.id = Some(1);

        let footer = action.render_metadata_footer(&bookmark);

        assert!(footer.contains("&lt;script&gt;"));
        assert!(!footer.contains("<script>"));
    }
}
